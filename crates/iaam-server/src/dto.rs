//! Transport representations (§3.2).
//!
//! DTOs live here and never move into the common crate: a common crate
//! of types quickly becomes a dumping ground, and the formally independent core
//! ends up depending on the layer that knows about everything.
//!
//! **Amounts are sent as decimal strings**, not floating-point
//! numbers: the JSON number `0.1` in binary floating point is not equal to one
//! tenth, and a monetary amount passed through it ceases to be a fact.

use crate::action_catalog::{ActionCatalog, ActionOperation};
use crate::error::ApiError;
use iaam_app::error::AppError;
use iaam_app::ingest::classification::{
    Answer, AnswerShape, Classification, FarSide, Movement, RuleMatcher,
};
use iaam_app::ingest::journal_event::{JournalFact, SubmittedJournalEvent};
use iaam_app::ingest::observation::{
    Intake, ObservedCounterparty, ObservedDirection, ObservedRow, RowIdentity,
};
use iaam_app::ingest::operation::{OperationDates, OperationKind, SubmittedOperation};
use iaam_app::ingest::{Rejection, Verdict};
use iaam_app::ports::{
    BrokerAccessView, BrokerEnvironment, CashAssetClass, CategoryRuleView, CategoryView,
    ClassificationRuleView, DecisionRecord, IssuedToken, NegativeBalanceExpectation, Scope,
    TokenView,
};
use iaam_app::ports::{ImportSessionSummaryView, ImportSessionView, Recorded};
use iaam_app::scenarios::categories::{
    CategoryMove, CategoryPreviewRow, CategoryRuleImpact, MonthlyImpact,
};
use iaam_app::scenarios::classification::{
    ClassifiedAs, PlannedCorrection, PlannedCorrectionRefusal, RecomputePlan, RuleChange,
    classified_as, outcome_from, rule_from_view,
};
use iaam_app::scenarios::correction::{
    CorrectionOutcome, CorrectionRequest, ImportCorrectionOutcome, StandingRule,
};
use iaam_app::scenarios::import_session::AccountDirectory;
use iaam_app::scenarios::import_session::{
    AnswerableQuestion, ControlReconciliation, FactBasis, HeldRow, ImportPlan, NoFactReason,
    PlannedFact, Readiness, ReconciliationOutcome, ResemblingRow, RetainedRow, RetentionReason,
    RowReconciliation, SettledRow,
};
// The question's own generalisation, in a block of its own rather than merged
// into the list above: this file is edited by several changes at once, and one
// name added to a wrapped list reflows every line of it.
use iaam_app::scenarios::import_session::Generalisation;
// Why a question stopped waiting without an answer (`iaam-m2oi`), in a block of
// its own for the reason the block above gives.
use iaam_app::scenarios::import_session::QuestionSettlement;
// Wave T's own names, in a block of their own for the reason the block above
// gives: this file is edited by several changes at once.
use iaam_app::ingest::profile::ProfileCatalogue;
use iaam_app::scenarios::import_session::PlannedOrigin;
// Wave X's own names, in a block of their own for the reason the two blocks
// above give: this file is edited by several changes at once, and a name added
// to a wrapped list reflows every line of it.
use iaam_app::actions::{OwnerQuestion, ReportStanding};
use iaam_app::scenarios::import_session::{AnswerReach, AnsweredQuestions, stored_alternatives};
// What one answer's standing decision would settle before it stands
// (`iaam-uibl`), in a block of its own for the reason the blocks above give.
use iaam_app::scenarios::import_session::{AnswerRuleForecast, Undecided};
// Wave Y's own names, in a block of their own for the reason the blocks above
// give: this file is edited by several changes at once, and a name added to a
// wrapped list reflows every line of it.
use iaam_app::scenarios::import_session::{PrintedRow, RowShape};
// Wave Z's own names, in a block of their own for the reason every block above
// gives: this file is edited by several changes at once, and a name added to a
// wrapped list reflows every line of it.
use iaam_app::scenarios::import_session::{RowGroup, SharedMovement, SharedRow};
use iaam_app::scenarios::reports::{
    AccountBalanceRow, AssetSnapshot, BalancesReport, CashFigure, Caveat, CaveatSubject,
    ContributionsOutcome, HeldContribution, HeldRows, HeldSession, MoneyFlowOutcome,
    PopulationAccount, ReportConfidence, ReportPopulation, ReturnsOutcome,
};
use iaam_app::scenarios::source_profile::{DocumentImport, DocumentRow};
use iaam_app::scenarios::transfer_pairing::{CashLeg, ConfirmedPairing, LegOrigin, Proposals};
use iaam_core::batch::{BatchTotal, ControlCheck, ControlComparison, ControlSection, IntervalFit};
use iaam_core::bond::offer::OfferChoice;
use iaam_core::category::{CategoryMatcher, DescriptionMatchMode};
use iaam_core::event::corporate_action::{BasisTransferRule, CorporateAction, FractionalTreatment};
use iaam_core::event::correction::SupersededBy;
use iaam_core::event::kind::{FeeOrigin, IncomeKind, TaxOrigin};
use iaam_core::event::offer::{OfferExerciseAction, OfferSubmissionId, OfferWindowId};
use iaam_core::event::source_row::{RefusedRow, RowName};
use iaam_core::ids::{AccountId, CustodyId, EventId, InstrumentId};
use iaam_core::instrument::AliasNamespace;
use iaam_core::money::{CurrencyCode, Money, MoneyError, PerUnitAmount, PostedMinor, Quantity};
use iaam_core::numeric::decimal::Dec;
use iaam_core::projection::money_flow::MoneyFlowError;
use iaam_core::reconciliation::check::{
    ClaimOutcome, ClaimValue, DiscrepancyReason, ObservationBasis,
};
use iaam_core::reconciliation::claim::{BalancePoint, ControlClaim};
use iaam_core::reconciliation::{ClaimCheck, Dimension, ReconciliationStatus, Taint};
use iaam_core::report::contributions::{CONTRIBUTION_DEFINITION, ContributionFigures};
use iaam_core::returns::zero_reinvestment::{
    BondScenarioResult, IrrLabel, LifetimeCohortMetric, ProspectiveMetric, ZeroReinvestmentMetrics,
};
use iaam_core::returns::{
    AmountQualification, BondPositionAttributes, Computed, DataQuality, EvaluatedPosition,
    ExecutabilityShares, LiquidationEstimate, MaterialIssue, NotComputable, PositionCoverage,
    PrincipalUnknownReason, ReturnsReport, UncoveredPosition,
};
use iaam_core::rules::{ExpectedPosting, PostingKind};
use iaam_core::valuation::{
    PriceDecision, PriceFreshness, PriceOrigin, PriceProvenance, PriceQuality, PriceSelection,
    QuotationBasis, SelectedPrice, SourceExecutability,
    UncoveredReason as CandidateUncoveredReason,
};
use rust_decimal::Decimal;
use serde::de;
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use time::{Date, OffsetDateTime};
use utoipa::openapi::RefOr;
use utoipa::openapi::schema::Schema;
use utoipa::{IntoParams, PartialSchema, ToSchema};

use uuid::Uuid;

use crate::vocabulary::{
    DataQualityStatusDto, NegativeCashClassificationDto, NotComputableCodeDto,
    PositionFailureCodeDto, ProvidedByDto, ReconciliationOutcomeDto, ReconciliationReasonDto,
    VerdictCodeDto, described_vocabulary,
};

// Custom date format: the standard serialisation of `time::Date` is not
// a «YYYY-MM-DD» string, and without this line the API would accept dates
// in an unpredictable format. Verified by execution: without it, body parsing
// fails with «invalid type: string "2025-01-01", expected a `Date`».
time::serde::format_description!(iso_date, Date, "[year]-[month]-[day]");

/// Transport currency code. A separate type because the core's `CurrencyCode`
/// knows nothing about OpenAPI and should not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "UPPERCASE")]
pub enum CurrencyDto {
    Rub,
    Usd,
    Eur,
    Cny,
    Xau,
}

impl CurrencyDto {
    #[must_use]
    pub const fn to_domain(self) -> CurrencyCode {
        match self {
            Self::Rub => CurrencyCode::Rub,
            Self::Usd => CurrencyCode::Usd,
            Self::Eur => CurrencyCode::Eur,
            Self::Cny => CurrencyCode::Cny,
            Self::Xau => CurrencyCode::Xau,
        }
    }

    #[must_use]
    pub const fn from_domain(currency: CurrencyCode) -> Self {
        match currency {
            CurrencyCode::Rub => Self::Rub,
            CurrencyCode::Usd => Self::Usd,
            CurrencyCode::Eur => Self::Eur,
            CurrencyCode::Cny => Self::Cny,
            CurrencyCode::Xau => Self::Xau,
        }
    }
}

/// Transport price quality.
///
/// Values we have already computed — carry-forward to a non-working day and
/// threshold-based staleness — are not representable inputs: they are conclusions
/// of valuation policy, not what the source asserts. Recording them as facts
/// would erase the distinction between an observation and our conclusion
/// (docs/decisions/0002-polnota-ocenki-i-ispolnimost-ceny-dve-osi.md).
/// Domain PriceQuality is broader: it must be able to read the old journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PriceQualityDto {
    Executable,
    PreviousClose,
    OwnerEstimate,
}

impl PriceQualityDto {
    #[must_use]
    pub const fn to_domain(self) -> PriceQuality {
        match self {
            Self::Executable => PriceQuality::Executable,
            Self::PreviousClose => PriceQuality::PreviousClose,
            Self::OwnerEstimate => PriceQuality::OwnerEstimate,
        }
    }
}

/// Transport income type.
///
/// There is no «other» variant, just as in the core: a bucket that cannot
/// support a decision is indistinguishable from ignorance, and ignorance is
/// represented by the field's absence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum IncomeKindDto {
    Coupon,
    Dividend,
    DepositInterest,
    SecuritiesLendingIncome,
}

impl IncomeKindDto {
    #[must_use]
    pub const fn to_domain(self) -> IncomeKind {
        match self {
            Self::Coupon => IncomeKind::Coupon,
            Self::Dividend => IncomeKind::Dividend,
            Self::DepositInterest => IncomeKind::DepositInterest,
            Self::SecuritiesLendingIncome => IncomeKind::SecuritiesLendingIncome,
        }
    }
    #[must_use]
    pub const fn from_domain(value: IncomeKind) -> Self {
        match value {
            IncomeKind::Coupon => Self::Coupon,
            IncomeKind::Dividend => Self::Dividend,
            IncomeKind::DepositInterest => Self::DepositInterest,
            IncomeKind::SecuritiesLendingIncome => Self::SecuritiesLendingIncome,
        }
    }
}

/// Transport fee provenance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FeeOriginDto {
    Brokerage,
    Depositary,
    AccountMaintenance,
    MarginInterest,
    Other,
}

impl FeeOriginDto {
    #[must_use]
    pub const fn to_domain(self) -> FeeOrigin {
        match self {
            Self::Brokerage => FeeOrigin::Brokerage,
            Self::Depositary => FeeOrigin::Depositary,
            Self::AccountMaintenance => FeeOrigin::AccountMaintenance,
            Self::MarginInterest => FeeOrigin::MarginInterest,
            Self::Other => FeeOrigin::Other,
        }
    }
}

/// Transport tax provenance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TaxOriginDto {
    WithheldAtSource,
    SelfPaid,
}

impl TaxOriginDto {
    #[must_use]
    pub const fn to_domain(self) -> TaxOrigin {
        match self {
            Self::WithheldAtSource => TaxOrigin::WithheldAtSource,
            Self::SelfPaid => TaxOrigin::SelfPaid,
        }
    }
}

/// Operation dates.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, ToSchema)]
pub struct OperationDatesDto {
    #[serde(
        default,
        with = "iso_date::option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<String>, format = Date, example = "2026-01-15")]
    pub trade: Option<Date>,
    #[serde(
        default,
        with = "iso_date::option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<String>, format = Date)]
    pub settled: Option<Date>,
    #[serde(
        default,
        with = "iso_date::option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<String>, format = Date)]
    pub cash_posted: Option<Date>,
    #[serde(
        default,
        with = "iso_date::option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<String>, format = Date)]
    pub paid: Option<Date>,
}

/// Owner's confidence in the quantity of the reconstructed position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CertaintyDto {
    Known,
    #[default]
    Estimated,
}

impl CertaintyDto {
    fn to_domain(self) -> iaam_core::event::kind::Certainty {
        match self {
            Self::Known => iaam_core::event::kind::Certainty::Known,
            Self::Estimated => iaam_core::event::kind::Certainty::Estimated,
        }
    }
}

/// Owner's confidence in the acquisition date.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DateCertaintyDto {
    Known,
    Estimated,
    #[default]
    Unknown,
}

impl DateCertaintyDto {
    fn to_domain(self) -> iaam_core::event::kind::DateCertainty {
        match self {
            Self::Known => iaam_core::event::kind::DateCertainty::Known,
            Self::Estimated => iaam_core::event::kind::DateCertainty::Estimated,
            Self::Unknown => iaam_core::event::kind::DateCertainty::Unknown,
        }
    }
}

/// Confidence that the tax basis is documented.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BasisCertaintyDto {
    Documented,
    Estimated,
    #[default]
    Unknown,
}

impl BasisCertaintyDto {
    fn to_domain(self) -> iaam_core::event::kind::BasisCertainty {
        match self {
            Self::Documented => iaam_core::event::kind::BasisCertainty::Documented,
            Self::Estimated => iaam_core::event::kind::BasisCertainty::Estimated,
            Self::Unknown => iaam_core::event::kind::BasisCertainty::Unknown,
        }
    }
}

/// Owner's ternary assertion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TristateDto {
    Yes,
    No,
    #[default]
    Unknown,
}

impl TristateDto {
    fn to_domain(self) -> iaam_core::event::kind::Tristate {
        match self {
            Self::Yes => iaam_core::event::kind::Tristate::Yes,
            Self::No => iaam_core::event::kind::Tristate::No,
            Self::Unknown => iaam_core::event::kind::Tristate::Unknown,
        }
    }
}

/// Whether a fact asserted by the owner is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum KnowledgeDto {
    Known,
    #[default]
    Unknown,
}

impl KnowledgeDto {
    fn to_domain(self) -> iaam_core::event::kind::Knowledge {
        match self {
            Self::Known => iaam_core::event::kind::Knowledge::Known,
            Self::Unknown => iaam_core::event::kind::Knowledge::Unknown,
        }
    }
}

/// Owner's assertions about the reconstructed opening (§10.7).
///
/// An absent `assertions` field means that the owner did not
/// assert anything; default values preserve this lack of knowledge rather than
/// infer confidence from whether other fields are populated.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct OpeningAssertionsDto {
    #[serde(default)]
    pub quantity: CertaintyDto,
    #[serde(
        default,
        with = "iso_date::option",
        skip_serializing_if = "Option::is_none"
    )]
    /// The day the owner says the position was acquired.
    ///
    /// **What is asserted here reaches the reconciliation of postings.** The
    /// acquisition date is what the ownership boundary is drawn with: without
    /// one there is no date to check a posting against, so every posting on
    /// that security is reported in `material_issues` as unverifiable instead
    /// of being checked and passing.
    ///
    /// So ask the owner for the day if he remembers it. If he does not, leave
    /// the field out and let `acquisition_date_certainty` stand at `unknown`.
    /// Substituting the start of the journal is the one answer that must not be
    /// given: it draws a boundary nobody asserted, the reconciliation then
    /// checks the postings against it, and they agree — which is a clean report
    /// about a date that was invented on this side of the wire.
    #[schema(value_type = Option<String>, format = Date)]
    pub acquisition_date: Option<Date>,
    #[serde(default)]
    pub acquisition_date_certainty: DateCertaintyDto,
    #[serde(default)]
    pub tax_basis: BasisCertaintyDto,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basis_currency: Option<CurrencyDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basis_rate: Option<String>,
    #[serde(default)]
    pub fees_included: TristateDto,
    #[serde(default)]
    pub ldv_eligibility: KnowledgeDto,
    #[serde(default)]
    pub prior_corporate_actions: KnowledgeDto,
}

impl OpeningAssertionsDto {
    fn to_domain(&self) -> Result<iaam_core::event::kind::OpeningAssertions, Rejection> {
        let basis_rate = self
            .basis_rate
            .as_ref()
            .map(|value| decimal(value, "assertions.basis_rate").map(Dec::new))
            .transpose()?;
        Ok(iaam_core::event::kind::OpeningAssertions {
            quantity: self.quantity.to_domain(),
            acquisition_date: self.acquisition_date,
            acquisition_date_certainty: self.acquisition_date_certainty.to_domain(),
            tax_basis: self.tax_basis.to_domain(),
            basis_currency: self.basis_currency.map(CurrencyDto::to_domain),
            basis_rate,
            fees_included: self.fees_included.to_domain(),
            ldv_eligibility: self.ldv_eligibility.to_domain(),
            prior_corporate_actions: self.prior_corporate_actions.to_domain(),
        })
    }
}

/// What the row **was**, and the sign and the scale every amount below is
/// stated in.
///
/// **Amounts are always positive.** The sign is carried by the kind and never
/// by the number: a deposit and a withdrawal are two kinds, not one sum with
/// two signs, and a negative amount is refused rather than read as the outgoing
/// half of something. The single exception is `unresolved_direction`, which
/// transcribes the sign the source printed — there the sign is evidence about a
/// direction nobody has concluded yet, and making it positive would discard it.
///
/// **An amount's scale must not exceed the currency's minor unit.** A surplus
/// digit after the separator is refused and not rounded away: rounding at the
/// input substitutes a convenient number for a fact, and a fact is what the
/// journal is asked to keep.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OperationKindDto {
    Deposit {
        amount: String,
        currency: CurrencyDto,
    },
    Withdrawal {
        amount: String,
        currency: CurrencyDto,
    },
    /// Money a counterparty returned. It reverses spending rather than adding
    /// to income: a returned purchase must not appear as money arriving.
    Refund {
        amount: String,
        currency: CurrencyDto,
    },
    /// A movement between two of the owner's own accounts: **one row, submitted
    /// once, from the sending side**.
    ///
    /// The operation's own account is the one the money left and `to_account`
    /// is the one it arrived at. The system writes both movements from this
    /// single row — the sending account debited, the receiving account
    /// credited, in one fact that holds both — so there is deliberately no way
    /// to state the receiving half on its own.
    ///
    /// That is the shape to hold on to where two banks each print the same
    /// movement, an outgoing row in one statement and an incoming row in the
    /// other. A row per printed side records **two transfers** rather than the
    /// two halves of one, and both accounts then move by twice the sum. Import
    /// the sending side and drop the receiving row.
    ///
    /// Three refusals follow, each of them reached before by a caller producing
    /// entirely plausible output:
    ///
    /// - **The amount is positive**, like every other amount here. A negative
    ///   one is refused, not read as "the outgoing leg": direction is carried by
    ///   the two accounts, so the sign has nothing left to say.
    /// - **The two accounts must differ.** A transfer to itself moves nothing,
    ///   and it is refused on `to_account`.
    /// - **A transfer is not a deposit plus a withdrawal.** Those two say the
    ///   money crossed the boundary of the owner's accounts, and a report counts
    ///   them as money entering and money leaving; a transfer says it stayed
    ///   inside and merely moved. Recording one as a pair overstates both what
    ///   came in and what went out, in the same month.
    ///
    /// Where the caller cannot tell whether the far side is one of his accounts
    /// at all, this is not the variant: `unresolved_direction` states what the
    /// source stated and leaves the question to the owner.
    Transfer {
        to_account: Uuid,
        amount: String,
        currency: CurrencyDto,
    },
    /// Exchange one currency for another in the same account. Fees are separate operations.
    CurrencyExchange { sold: AmountDto, bought: AmountDto },
    /// Securities leaving the account without a cash payment or stated custody.
    SecuritiesTransferOut { instrument: Uuid, quantity: String },
    Buy {
        instrument: Uuid,
        /// Where the security is kept, when the source states one. A bank
        /// statement states none, and a caller is no longer made to invent
        /// one: custody is description here, not a position's identity.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        custody: Option<Uuid>,
        quantity: String,
        amount: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fee: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        accrued_interest: Option<String>,
        currency: CurrencyDto,
    },
    Sell {
        instrument: Uuid,
        /// Where the security is kept, when the source states one. A bank
        /// statement states none, and a caller is no longer made to invent
        /// one: custody is description here, not a position's identity.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        custody: Option<Uuid>,
        quantity: String,
        amount: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fee: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        accrued_interest: Option<String>,
        currency: CurrencyDto,
    },
    Income {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instrument: Option<Uuid>,
        amount: String,
        currency: CurrencyDto,
        /// Type of income. An absent field means «not asserted»:
        /// without it, the API would continue to lose the type from a journal that
        /// already knows how to store it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<IncomeKindDto>,
    },
    Fee {
        amount: String,
        currency: CurrencyDto,
        origin: FeeOriginDto,
    },
    Tax {
        /// Positive for a charge, negative for a refund.
        amount: String,
        currency: CurrencyDto,
        origin: TaxOriginDto,
        #[serde(default)]
        instrument: Option<Uuid>,
    },
    /// A reconstructed opening (§10.7): the cash the account is stated to have
    /// held before the journal began, recorded as **one more movement**, not
    /// as a balance the account is set to.
    ///
    /// This is the field a caller most often misreads, and the name is why:
    /// "opening" reads as *the balance at the start*, and the natural
    /// correction for a wrong one reads as sending it again with the right
    /// figure. It is not a correction — recording a second `opening_cash` on
    /// an account that already holds one does not replace it, it **adds** to
    /// it, because every movement here, this one included, is folded by
    /// addition and nothing overwrites anything else. An account already
    /// carrying a reconstructed opening that gets a second one holds the sum
    /// of both, silently.
    ///
    /// **There is no call that assigns a balance — none of this API's
    /// operations does.** To change a wrong opening, retract it with
    /// `submit_corrections` and record the right one in its place; do not send
    /// a second `opening_cash` meaning "no, actually it was X". A control
    /// assertion (`record_owner_balance`) is not that call either: it posts no
    /// movement of its own, so it is evidence to reconcile the fold against,
    /// never a way to change it.
    OpeningCash {
        /// Signed, and the sign is the only place the direction is stated:
        /// positive is cash the account is stated to have held, negative is a
        /// stated opening debit — an overdraft or a margin balance carried
        /// forward from before the journal began. Unlike `deposit` and
        /// `withdrawal`, which are always positive because the kind itself
        /// carries the direction, `opening_cash` is one kind for both
        /// directions. See the variant's own documentation for why a second
        /// reading of the balance is not how a wrong one is corrected.
        amount: String,
        currency: CurrencyDto,
    },
    /// What the owner says his securities on this account are worth, with no
    /// instrument named and no composition (`iaam-k3gh.11`).
    ///
    /// **The state this exists for is the ordinary one: a broker the owner
    /// has not connected.** Before this, the only way to say "there is money
    /// invested here, composition not broken out" was `opening_cash` with a
    /// note — which puts a securities figure in the cash dimension and
    /// overstates the account's cash by exactly the amount that is not cash
    /// at all. This variant states the securities half honestly instead: a
    /// figure, with no instrument and no quantity, kept out of `cash`
    /// entirely.
    ///
    /// **Unlike [`Self::OpeningCash`], a second one replaces the first
    /// rather than adding to it.** This fact posts no leg — it names no
    /// instrument to post a security leg against — so there is nothing for
    /// two of them to accumulate through. The report instead reads the
    /// assertion dated at or before the report date that is latest, exactly
    /// as it reads the latest price for an instrument: a second
    /// `stated_securities_value` on this account **supersedes** the first,
    /// and the report never sums two of them.
    ///
    /// **A full position synchronisation supersedes this too, automatically.**
    /// Once the account carries a real position fact — an `opening_position`
    /// operation or a trade naming an instrument — this figure is no longer
    /// read for it, however recently it was dated. Nothing needs to name this
    /// assertion or retract it: the presence of a real position is what
    /// retires it.
    ///
    /// **It does not silence the coverage gap it stands in for.** The account
    /// is still one whose composition the journal does not know, and
    /// `position_facts_missing` goes on naming it. What this closes is a
    /// second, narrower caveat, `securities_value_asserted`, which fires only
    /// while the figure is active and says the total includes a number the
    /// owner asserted rather than one the system derived.
    StatedSecuritiesValue {
        /// Always positive: a securities value of nothing is not asserted at
        /// all, and shorts are out of scope for this API.
        amount: String,
        currency: CurrencyDto,
    },
    /// A reconstructed opening (§10.7) for one instrument, on the same terms as
    /// [`Self::OpeningCash`]: `quantity` is added to whatever the account
    /// already holds of this instrument, not assigned as the position. Two
    /// `opening_position` operations for the same account and instrument do
    /// not disagree with each other — the second does not replace the first —
    /// they **combine**, and the account then shows the sum of both.
    ///
    /// **There is no call that assigns a holding.** To change a wrong opening,
    /// retract it with `submit_corrections` and record the right one; a
    /// control assertion over positions is not a substitute, for the same
    /// reason it is not one for cash — it posts no leg and changes nothing
    /// here.
    OpeningPosition {
        instrument: Uuid,
        /// Where the security is kept, when the source states one. A bank
        /// statement states none, and a caller is no longer made to invent
        /// one: custody is description here, not a position's identity.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        custody: Option<Uuid>,
        /// Added to whatever quantity of this instrument the account already
        /// holds — see the variant's own documentation for why a second
        /// opening is not how a wrong one is corrected. Always positive: a
        /// negative holding has no meaning here.
        quantity: String,
        /// This lot's own cost, not a re-statement of the average cost across
        /// everything the account already holds of this instrument. A second
        /// `opening_position` opens a second lot; it does not revise the first
        /// one's cost basis.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost_basis: Option<String>,
        currency: CurrencyDto,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        assertions: Option<OpeningAssertionsDto>,
    },
    Valuation {
        instrument: Uuid,
        price: String,
        currency: CurrencyDto,
        quality: PriceQualityDto,
    },
    /// A row the source did not resolve, submitted as the source stated it.
    ///
    /// Every other variant here is a conclusion. A bank row that prints a word
    /// meaning "internal to this institution" beside an amount is not one:
    /// `deposit` and `withdrawal` assert a direction the source did not give,
    /// and `transfer` demands an account the caller does not know. Sending one
    /// of them anyway is how a withdrawal was recorded as a deposit and had to
    /// be corrected afterwards.
    ///
    /// So this variant states the observation and nothing more. It is not a
    /// weaker version of the others and does not replace them: a caller that
    /// **has** concluded is still right to say so, and should.
    UnresolvedDirection {
        /// The amount with the sign the source printed. It is not made
        /// positive: the sign is evidence about direction where the source used
        /// one, and making it positive discards that.
        amount: String,
        currency: CurrencyDto,
        /// The direction the source stated: `in`, `out`, `inner` or `unknown`.
        ///
        /// `inner` is a stated direction that does not resolve to one — the
        /// money did not leave the institution, and which of the owner's
        /// accounts was on which side is not said. Omitting the field means
        /// `unknown`: the source said nothing at all, which is a weaker
        /// statement than `inner` and is kept apart from it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        direction: Option<String>,
        /// The party the source named, verbatim, when it named one.
        ///
        /// A name, not an account identifier: recognising it as one of the
        /// owner's accounts is a conclusion, and this shape exists so the
        /// caller does not have to reach one. The server resolves it against
        /// the owner's directory, and a counterparty it recognises settles the
        /// row with no question asked.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        counterparty: Option<String>,
        /// What the source said about **whose** account is on the far side:
        /// `own_account` or `unstated`. Omitting the field means `unstated`.
        ///
        /// `own_account` is the source asserting that the other side is one of
        /// the owner's own accounts, without saying which. It is a stronger
        /// claim than `direction: "inner"` — which says only that the money did
        /// not leave the institution, and is equally true of a payment to a
        /// stranger who banks there — and a weaker one than naming the account,
        /// which the source did not do.
        ///
        /// **Send it only where the export says so in words.** It is a
        /// transcription, like `direction` and unlike anything a converter
        /// works out: deciding that a counterparty is one of the owner's own
        /// accounts is a conclusion, it is reached on this side of the wire
        /// against his directory, and stating it here would put a guess where a
        /// quotation belongs.
        ///
        /// It carries **no direction**, deliberately: the sources that make
        /// this claim commonly print no direction beside it, and that pairing
        /// is exactly the row this field exists for. Such a row is recorded as
        /// a movement between the owner's own accounts with the far side
        /// unnamed, and no question is raised about it.
        ///
        /// A row that asserts it **and** states a direction is the other case,
        /// and it does not behave the same way: it posts **one leg**, on this
        /// account, the way the source said the money ran.
        /// It still does not send money out of the **perimeter** — the far side
        /// is the owner's, by the source's own words — so that leg is his money
        /// moving inside his own accounts and is neither spending nor income,
        /// however a report or a client words it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        far_side: Option<String>,
        /// The document the row was read out of, as the source names it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_document: Option<String>,
    },
}

/// Complete operation.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OperationDto {
    /// The account this row is on, named however the caller can name it: this
    /// account's iaam identifier, or the identifier its source prints for it —
    /// its `provider_account_id`, or one of its aliases, a card among them.
    ///
    /// The same field, the same tiering and the same refusals as
    /// `source.account` on the declaration, because it is the same question. It
    /// used to be a `Uuid` while the declaration took either, which left one
    /// flow answering «which account is this» in two vocabularies: a caller
    /// holding a statement could open a session by the number its bank prints
    /// and then had to copy an identifier out of the response to say the same
    /// thing again, row by row.
    ///
    /// A caller sending an iaam identifier is answered exactly as it was: an
    /// identifier that parses as one of the owner's accounts *is* that account,
    /// before any other tier is consulted, and JSON has always carried it as a
    /// string.
    ///
    /// A row naming no account of the owner's, or naming two, is **one rejected
    /// row** and not a rejected request (§10.1). A row that names an account
    /// other than the one the batch declared is still the whole batch's problem,
    /// and is refused as it always was: that row contradicts a statement the
    /// caller made over all of them.
    ///
    /// **Three vocabularies are read, and only two of them are a caller's to
    /// send.** iaam's own identifier, then the identity the account's source
    /// prints for it, then the owner's title for it. Send the first where you
    /// have it, send the second where the file you are reading prints it, and
    /// do not send the title. It resolves only so that documents written before
    /// the other two existed keep parsing: a title is a string the owner may
    /// change tomorrow, and two of his accounts may carry one title, which is
    /// refused rather than guessed at.
    pub account: String,
    #[serde(flatten)]
    pub kind: OperationKindDto,
    #[serde(default)]
    pub dates: OperationDatesDto,
    /// A name the caller gives **the fact**, so sending it twice records it
    /// once (§10.6, level two).
    ///
    /// A key names a fact, not a slot. Re-sending under a key the journal
    /// already holds is answered `duplicate` with the identifier of the first
    /// event, whatever the rest of the body says — the key is matched before
    /// the operation is compared to anything, so a **corrected** row under a
    /// key already used writes nothing and the journal keeps the wrong number.
    /// The response is a success, and it is easy to read as "the correction
    /// landed".
    ///
    /// This is the natural first move of an agent client — "the numbers were
    /// wrong, so I fixed them and resent" — and it is precisely the one that
    /// does nothing. **A fact that turned out wrong is corrected, never
    /// resent**: `POST /v1/corrections` with a `replacement` retracts the
    /// recorded event and states what should have stood instead, and it is the
    /// only thing that changes a number already in the journal. Re-use is not
    /// reversal: nothing on the ingest path writes a retraction, so a repeated
    /// submission is a no-op rather than a retract-and-add.
    ///
    /// The key is scoped to the **owner**, not to the account, the source or
    /// the import: two unrelated statements whose rows are keyed `row-1` are
    /// one fact as far as this field is concerned. Construct keys that are
    /// unique across everything the owner will ever import — the document and
    /// the row within it, rather than the row alone.
    ///
    /// Omitting it is not a lesser version of sending it. Without a key a
    /// second submission of the same row is a second event, because two
    /// identical purchases on one day are an ordinary thing and the system has
    /// no right to merge them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_operation_id: Option<String>,
    /// The source's own word for what the row was **for**, verbatim.
    ///
    /// Evidence, never a verdict: the owner's rules may match it, and nothing
    /// here turns it into one of his categories or into a decision about what
    /// the row was. Send the source's category column and nothing else — an
    /// operation-type word belongs in `source_kind` beside it, and putting it
    /// here makes every rule written on a real category miss this row.
    ///
    /// **Two of his rule vocabularies read it.** A category rule with a
    /// `source_category` matcher says which of his categories the row belongs
    /// in; a classification rule with a `source_category` condition says what
    /// the row *is* — a fee, income, a movement between his own accounts. The
    /// second was added by `iaam-93lz`; before it, a source's category could be
    /// transcribed through this whole channel and no classification rule could
    /// name it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_category: Option<String>,
    /// The category the **owner himself** filed the row under, at the source,
    /// verbatim.
    ///
    /// A different field from `source_category` above it, and the difference is
    /// whose decision it is: that one is the institution's own word, this one is
    /// a decision the owner took in the institution's app which the export
    /// prints back. Relay it where the document prints it and never fill it in:
    /// it is his, and a converter writing one is a converter deciding what his
    /// money was.
    ///
    /// It is not a category of his **here**. Nothing maps it: what a word of his
    /// at his bank is called in this system is a question asked once per
    /// distinct value, and this field is only the evidence that question is put
    /// about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_category: Option<String>,
    /// The standardised code the source printed for the row, verbatim.
    ///
    /// Assigned by the payment network rather than by the institution, so it is
    /// the one word on the row that means the same thing at another bank. Send
    /// it as text: it is an identifier printed with leading zeros and a number
    /// loses them. Absent where the source printed none, which it does on rows
    /// that are not a purchase from a merchant — nothing requires it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_code: Option<String>,
    /// The source's own word for what the row **was**, verbatim.
    ///
    /// The operation-type cell — "transfer", "card payment" — and a different
    /// fact from `source_category` beside it. On an observation it is the word
    /// `direction` was read out of, and it is kept beside that reading rather
    /// than instead of it, so a wrong reading is visible against the word it
    /// was made from.
    ///
    /// This field used to be absent, and an observation's `source_category`
    /// was read as if it were this one. A caller that has been sending its
    /// operation word in `source_category` should move it here: facts already
    /// recorded keep what they were stamped with, and nothing rewrites them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

fn decimal(value: &str, field: &str) -> Result<Decimal, Rejection> {
    value.parse::<Decimal>().map_err(|_| Rejection {
        field: field.to_owned(),
        expected: "a decimal number represented as a string".into(),
        actual: value.to_owned(),
    })
}

fn minor(value: &str, currency: CurrencyDto, field: &str) -> Result<i64, Rejection> {
    iaam_app::ingest::operation::to_minor_units(decimal(value, field)?, currency.to_domain(), field)
}

fn optional_minor(
    value: Option<&String>,
    currency: CurrencyDto,
    field: &str,
) -> Result<Option<i64>, Rejection> {
    match value {
        None => Ok(None),
        Some(raw) => minor(raw, currency, field).map(Some),
    }
}

impl OperationDto {
    /// Conversion to whatever the caller actually submitted.
    ///
    /// The two arms are the point: a conclusion is converted to an operation
    /// exactly as it always was, and an observation is converted to an
    /// observation rather than to a conclusion nobody made.
    ///
    /// The directory is an argument rather than something reached for, so the
    /// conversion stays the pure synchronous function it was: the caller reads
    /// the owner's accounts **once** per request and every row of the batch is
    /// resolved against that one reading.
    pub fn to_intake(&self, directory: &AccountDirectory) -> Result<Intake, Rejection> {
        if matches!(self.kind, OperationKindDto::UnresolvedDirection { .. }) {
            return self.intake_for_account(directory.resolve_row(&self.account)?);
        }
        Ok(Intake::Concluded {
            operation: Box::new(self.to_domain(directory)?),
        })
    }

    /// The natural key can be read before the printed account is resolved.
    pub fn intake_key(&self) -> Option<String> {
        match &self.kind {
            OperationKindDto::UnresolvedDirection {
                source_document, ..
            } => self.observation_identity(source_document.clone()).key(),
            _ => self
                .idempotency_key
                .as_ref()
                .map(|key| format!("idempotency/{key}")),
        }
    }

    fn observation_identity(&self, document: Option<String>) -> RowIdentity {
        RowIdentity {
            document,
            row: self.source_operation_id.clone(),
            idempotency_key: self.idempotency_key.clone(),
        }
    }

    pub fn intake_for_account(&self, account: AccountId) -> Result<Intake, Rejection> {
        let OperationKindDto::UnresolvedDirection {
            amount,
            currency,
            direction,
            counterparty,
            far_side,
            source_document,
        } = &self.kind
        else {
            return Ok(Intake::Concluded {
                operation: Box::new(self.operation_for_account(account, self.kind_to_domain()?)),
            });
        };
        Ok(Intake::Observed {
            row: Box::new(ObservedRow {
                account,
                direction: match direction.as_deref() {
                    Some(stated) => ObservedDirection::parse(stated)?,
                    // Absent means the source said nothing, which is
                    // `Unknown` and deliberately not `Inner`.
                    None => ObservedDirection::Unknown,
                },
                // `minor` and not the positivity check every conclusive kind
                // runs after it: those kinds derive the sign from the kind,
                // while an observation has no kind to derive it from. The
                // source's own sign is the only statement about direction there
                // is, and normalising it away would discard the evidence this
                // shape exists to carry.
                amount_minor: minor(amount, *currency, "amount")?,
                currency: currency.to_domain(),
                counterparty: counterparty
                    .clone()
                    .map_or(ObservedCounterparty::Unknown, ObservedCounterparty::Named),
                far_side: match far_side.as_deref() {
                    // Absent means the source said nothing about the far side,
                    // which is `Unstated` and is not «somebody else's».
                    None => FarSide::Unstated,
                    Some(stated) => FarSide::parse(stated)?,
                },
                // Each word from its own field. This read `source_category`,
                // so a source's category could not be transcribed at all and
                // the operation word landed in the category's slot
                // (`iaam-p683`).
                source_kind: self.source_kind.clone(),
                source_category: self.source_category.clone(),
                owner_category: self.owner_category.clone(),
                source_code: self.source_code.clone(),
                description: self.description.clone(),
                dates: OperationDates {
                    trade: self.dates.trade,
                    settled: self.dates.settled,
                    cash_posted: self.dates.cash_posted,
                    paid: self.dates.paid,
                },
                source_time: None,
                identity: self.observation_identity(source_document.clone()),
            }),
            // The caller is the reader. This route takes rows as JSON, so
            // nothing in this product read a document to produce them, and the
            // fact will record `ingest/manual/1`. There is deliberately no DTO
            // field behind this: a caller able to name its own reader could
            // claim a source profile's version for rows it typed, and the rows
            // one profile version wrote would stop being a set that can be
            // found and retracted.
            reader: None,
        })
    }

    /// Conversion to a domain operation.
    ///
    /// The only place where transport meets the domain. A rejection
    /// is returned with the field, the expected value and the received value — this is the response body
    /// `422` (§13).
    pub fn to_domain(&self, directory: &AccountDirectory) -> Result<SubmittedOperation, Rejection> {
        let kind = self.kind_to_domain()?;
        Ok(self.operation_for_account(directory.resolve_row(&self.account)?, kind))
    }

    fn operation_for_account(&self, account: AccountId, kind: OperationKind) -> SubmittedOperation {
        SubmittedOperation {
            account,
            kind,
            // No broker handle reaches this route: it carries what a document
            // or a caller stated, and `source_position_id` is a broker's own
            // identifier for a portfolio row.
            source_position_id: None,
            dates: OperationDates {
                trade: self.dates.trade,
                settled: self.dates.settled,
                cash_posted: self.dates.cash_posted,
                paid: self.dates.paid,
            },
            source_time: None,
            idempotency_key: self.idempotency_key.clone(),
            source_operation_id: self.source_operation_id.clone(),
            source_category: self.source_category.clone(),
            owner_category: self.owner_category.clone(),
            source_code: self.source_code.clone(),
            source_kind: self.source_kind.clone(),
            description: self.description.clone(),
            // This route takes an already-resolved operation kind, and
            // `OperationDto` carries no separate counterparty text for one:
            // the field exists to carry a counterparty forward from an
            // observation's own resolution, which does not pass through here.
            counterparty: None,
        }
    }

    fn kind_to_domain(&self) -> Result<OperationKind, Rejection> {
        Ok(match &self.kind {
            OperationKindDto::Deposit { amount, currency } => OperationKind::Deposit {
                amount_minor: minor(amount, *currency, "amount")?,
                currency: currency.to_domain(),
            },
            OperationKindDto::Withdrawal { amount, currency } => OperationKind::Withdrawal {
                amount_minor: minor(amount, *currency, "amount")?,
                currency: currency.to_domain(),
            },
            OperationKindDto::Refund { amount, currency } => OperationKind::Refund {
                amount_minor: minor(amount, *currency, "amount")?,
                currency: currency.to_domain(),
            },
            OperationKindDto::Transfer {
                to_account,
                amount,
                currency,
            } => OperationKind::Transfer {
                to: AccountId(*to_account),
                amount_minor: minor(amount, *currency, "amount")?,
                currency: currency.to_domain(),
            },
            OperationKindDto::CurrencyExchange { sold, bought } => {
                OperationKind::CurrencyExchange {
                    sold: sold.to_money("sold")?,
                    bought: bought.to_money("bought")?,
                }
            }
            OperationKindDto::SecuritiesTransferOut {
                instrument,
                quantity,
            } => OperationKind::SecuritiesTransferOut {
                instrument: InstrumentId(*instrument),
                quantity: Dec::new(decimal(quantity, "quantity")?),
            },
            OperationKindDto::Buy {
                instrument,
                custody,
                quantity,
                amount,
                fee,
                accrued_interest,
                currency,
            } => OperationKind::Buy {
                instrument: InstrumentId(*instrument),
                custody: custody.map(CustodyId),
                quantity: Dec::new(decimal(quantity, "quantity")?),
                gross_minor: minor(amount, *currency, "amount")?,
                fee_minor: optional_minor(fee.as_ref(), *currency, "fee")?,
                basis_fee: None,
                accrued_interest_minor: optional_minor(
                    accrued_interest.as_ref(),
                    *currency,
                    "accrued_interest",
                )?,
                currency: currency.to_domain(),
            },
            OperationKindDto::Sell {
                instrument,
                custody,
                quantity,
                amount,
                fee,
                accrued_interest,
                currency,
            } => OperationKind::Sell {
                instrument: InstrumentId(*instrument),
                custody: custody.map(CustodyId),
                quantity: Dec::new(decimal(quantity, "quantity")?),
                gross_minor: minor(amount, *currency, "amount")?,
                fee_minor: optional_minor(fee.as_ref(), *currency, "fee")?,
                basis_fee: None,
                accrued_interest_minor: optional_minor(
                    accrued_interest.as_ref(),
                    *currency,
                    "accrued_interest",
                )?,
                currency: currency.to_domain(),
            },
            OperationKindDto::Income {
                instrument,
                amount,
                currency,
                kind,
            } => OperationKind::Income {
                instrument: instrument.map(InstrumentId),
                gross_minor: minor(amount, *currency, "amount")?,
                currency: currency.to_domain(),
                kind: kind.map(IncomeKindDto::to_domain),
            },
            OperationKindDto::Fee {
                amount,
                currency,
                origin,
            } => OperationKind::Fee {
                amount_minor: minor(amount, *currency, "amount")?,
                currency: currency.to_domain(),
                origin: origin.to_domain(),
            },
            OperationKindDto::Tax {
                amount,
                currency,
                origin,
                instrument,
            } => OperationKind::Tax {
                instrument: instrument.map(InstrumentId),
                amount_minor: minor(amount, *currency, "amount")?,
                currency: currency.to_domain(),
                origin: origin.to_domain(),
            },
            OperationKindDto::OpeningCash { amount, currency } => OperationKind::OpeningCash {
                amount_minor: minor(amount, *currency, "amount")?,
                currency: currency.to_domain(),
            },
            OperationKindDto::StatedSecuritiesValue { amount, currency } => {
                OperationKind::StatedSecuritiesValue {
                    amount_minor: minor(amount, *currency, "amount")?,
                    currency: currency.to_domain(),
                }
            }
            OperationKindDto::OpeningPosition {
                instrument,
                custody,
                quantity,
                cost_basis,
                currency,
                assertions,
            } => OperationKind::OpeningPosition {
                instrument: InstrumentId(*instrument),
                custody: custody.map(CustodyId),
                quantity: Dec::new(decimal(quantity, "quantity")?),
                cost_basis_minor: optional_minor(cost_basis.as_ref(), *currency, "cost_basis")?,
                currency: currency.to_domain(),
                assertions: assertions
                    .as_ref()
                    .map(OpeningAssertionsDto::to_domain)
                    .transpose()?,
            },
            OperationKindDto::Valuation {
                instrument,
                price,
                currency,
                quality,
            } => OperationKind::Valuation {
                instrument: InstrumentId(*instrument),
                price: Dec::new(decimal(price, "price")?),
                currency: currency.to_domain(),
                quality: quality.to_domain(),
            },
            // An observation is not an operation, and refusing here rather than
            // inventing one is the whole of iaam-6qsa. The callers that reach
            // this function want a fact: a replacement correction supersedes an
            // event with a stated fact, and a row nobody has concluded cannot
            // supersede anything.
            OperationKindDto::UnresolvedDirection { .. } => {
                return Err(Rejection {
                    field: "type".into(),
                    expected: "an operation whose kind states what happened".into(),
                    actual: "unresolved_direction".into(),
                });
            }
        })
    }
}

/// The source the caller declares for this batch, and the import within it.
///
/// Without it the server mints a random source per request, and nothing
/// deduplicates across requests: a corrected re-submission would add a second
/// set of rows rather than replace the first (spec §6).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DeclaredSourceDto {
    /// Account the rows belong to, named however the caller can name it: this
    /// account's iaam identifier, or the identifier its source prints for it —
    /// its `provider_account_id`, or one of its aliases, a card among them.
    ///
    /// **One field and not two**, and that is the decision. A second field
    /// beside a `Uuid` one would create a request that fills both, and the
    /// server would then have to publish a precedence rule for a case the
    /// caller never meant. There is nothing to disambiguate here because the
    /// tiering already answers it: an identifier that parses as an account of
    /// the owner's *is* that account, before anything else is consulted, so a
    /// caller sending a `Uuid` — every caller written before this — is answered
    /// exactly as it was. Anything else is matched against the identity a source
    /// prints, then against aliases, then against the title, stopping at the
    /// first tier that matches anything; two accounts in that tier are refused
    /// rather than picked between, and the refusal names both.
    ///
    /// Widening this field is what removes the read-then-join an import used to
    /// begin with: a statement prints an account number, and a caller holding
    /// one no longer has to fetch `/v1/accounts` to translate it before it can
    /// send a single row.
    ///
    /// Every operation in the batch must still name the account this resolves
    /// to, by its iaam identifier: the declaration says whose rows these are,
    /// and a row that disagreed would be recorded against one account while
    /// carrying the import identity of another.
    pub account: String,
    /// How the rows arrived: `file`, `paste`, `manual`.
    pub channel: String,
    /// What names this import within the account and channel — a statement
    /// period, an export file name, a run identifier.
    ///
    /// Two submissions carrying the same label are one import: re-sending a
    /// batch under its own label retracts and adds nothing. Two submissions
    /// labelled differently are two imports, and
    /// `POST /v1/corrections/imports` retracts exactly the one it names.
    ///
    /// Optional, and omitting it has a meaning rather than being a default:
    /// the rows belong to no named import, and they are retracted together
    /// with every other unnamed row of the same account and channel. Every
    /// import worth retracting on its own should be labelled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Intake request.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SubmitOperationsRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<DeclaredSourceDto>,
    pub operations: Vec<OperationDto>,
}

/// One correction the owner submits.
///
/// Tagged on `relation` and named exactly as [`iaam_core::event::Relation`] is,
/// because the tag *is* the relation written into the journal. A wire word that
/// differed from the journal's would make the caller translate between two
/// vocabularies for one concept.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(tag = "relation", rename_all = "snake_case")]
pub enum CorrectionDto {
    /// Retract the target. It stays in the journal and stops being effective.
    Reversal {
        /// Identifier of the event to retract.
        target: Uuid,
    },
    /// Supersede the target with the operation given here.
    ///
    /// The whole operation, not a patch of one: the journal records facts as
    /// stated, and a partial correction would leave it holding a value nobody
    /// ever submitted.
    Replacement {
        /// Identifier of the event being superseded.
        target: Uuid,
        /// Boxed so the enum is not sized for its largest variant: a reversal
        /// carries an identifier, a replacement carries a whole operation.
        operation: Box<OperationDto>,
    },
    /// Re-read the target through the server's classifier and supersede it with
    /// the named classification. The server owns any far-side account and legs.
    Reclassification {
        /// Identifier of the event being superseded.
        target: Uuid,
        /// The classification already named by a recomputation plan.
        classified_as: ClassifiedAsDto,
    },
}

/// Correct events the owner names.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SubmitCorrectionsRequest {
    /// Acknowledge that a retracted fact stops counting in every report, and
    /// that re-submitting the same rows does not bring it back.
    ///
    /// Required rather than implied: a correction rewrites what every
    /// downstream report says, and a bare call is indistinguishable from a
    /// mistake.
    #[serde(default)]
    pub acknowledge_retraction: bool,
    /// Applied together or not at all: a correction batch is one deliberate act,
    /// unlike an import, whose rows are judged one by one.
    ///
    /// **Diagnose before proposing.** The journal can be read back per row, so
    /// name the events a correction affects from what that reading found.
    /// Every target named here should already be known, not inferred: a
    /// correction proposed from a report's aggregate — "the total is off by
    /// this much, so retract something that size" — is a guess about which
    /// rows are wrong, and this field has no way to tell a diagnosed target
    /// from a guessed one.
    pub corrections: Vec<CorrectionDto>,
}

/// Correct one import, keyed on the declaration the caller made for it.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CorrectImportRequest {
    /// Acknowledge that the retracted facts stop counting in every report, and
    /// that re-submitting the same rows does not bring them back.
    #[serde(default)]
    pub acknowledge_retraction: bool,
    /// Return the impact without appending reversal facts.
    ///
    /// Preview uses the same target selection and journal snapshot as a real
    /// correction. It does not require acknowledgement because it writes
    /// nothing.
    #[serde(default)]
    pub dry_run: bool,
    /// The declaration the import was submitted under — the same account,
    /// channel and label.
    ///
    /// With the label, exactly that import is retracted and other imports
    /// through the same account and channel are left in force. Without it,
    /// what is retracted is every row of that account and channel that named
    /// no import — which is what rows recorded before imports could be named
    /// look like, and is the only way to reach them.
    ///
    /// **The bound is checked, not trusted.** This import is retracted only
    /// while its rows are still in force and nothing has been built on it: no
    /// row of it has been reversed or replaced by anyone, and no balance the
    /// owner named has been reconciled against the interval those rows fall
    /// in. Anything wider than that is his to undo, and a refusal names
    /// exactly which condition failed. Retracting the same import twice is
    /// refused too — the second attempt reporting the rows as already
    /// reversed is also the answer to whether the first attempt landed.
    pub source: DeclaredSourceDto,
}

/// One account's cash figure before and after an import retraction.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ImportCorrectionFigureDto {
    pub currency: CurrencyDto,
    pub before: String,
    pub after: String,
}

/// The facts and cash figures an import retraction touches on one account.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ImportCorrectionAccountDto {
    pub account: Uuid,
    pub facts: usize,
    pub figures: Vec<ImportCorrectionFigureDto>,
}

/// Impact summary computed before an import correction is written.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ImportCorrectionPreviewDto {
    #[serde(with = "iso_date::option")]
    #[schema(value_type = Option<String>, format = Date)]
    pub from: Option<Date>,
    #[serde(with = "iso_date::option")]
    #[schema(value_type = Option<String>, format = Date)]
    pub to: Option<Date>,
    pub accounts: Vec<ImportCorrectionAccountDto>,
}

/// Outcome of correcting one whole declared import.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ImportCorrectionDto {
    /// The source the retracted rows arrived through.
    pub source: Uuid,
    /// The import identity the correction was keyed on. Absent when the
    /// request named no label, in which case the unnamed rows of `source`
    /// were the target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import: Option<Uuid>,
    /// Effective events this import still had in the journal.
    pub affected: usize,
    /// Reversed by an earlier correction: a repeat run reports these and writes
    /// nothing.
    pub already_reversed: usize,
    /// Reversal facts written by this run. Nothing was deleted and nothing was
    /// mutated: each is a new event referencing the one it retracts.
    pub written: usize,
    /// The impact summary computed from the same target set before writing.
    pub preview: ImportCorrectionPreviewDto,
    /// Whether this call only previewed and deliberately wrote no facts.
    pub dry_run: bool,
}

impl CorrectionDto {
    /// Conversion to a domain correction.
    ///
    /// The rejection names the field of the operation, without the batch index:
    /// the caller's loop position is known to the handler, not to one element.
    pub fn to_domain(&self, directory: &AccountDirectory) -> Result<CorrectionRequest, Rejection> {
        Ok(match self {
            Self::Reversal { target } => CorrectionRequest::Reversal {
                target: EventId(*target),
            },
            Self::Replacement { target, operation } => CorrectionRequest::Replacement {
                target: EventId(*target),
                operation: Box::new(operation.to_domain(directory)?),
            },
            Self::Reclassification {
                target,
                classified_as,
            } => CorrectionRequest::Reclassification {
                target: EventId(*target),
                classification: classified_as.to_domain().map_err(|error| Rejection {
                    field: "classified_as".to_owned(),
                    expected: "a classification accepted by the classifier".to_owned(),
                    actual: error.to_string(),
                })?,
            },
        })
    }
}

/// Verdict for one correction, and the standing decision behind the row it
/// touched.
///
/// The verdict is flattened rather than nested, so a caller reading this route
/// reads the same object every other write route answers with, plus one field.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CorrectionVerdictDto {
    #[serde(flatten)]
    pub verdict: VerdictDto,
    /// The standing rule that filed the row you corrected, where the recorded
    /// fact names one.
    ///
    /// **Absent says nothing about rules, and never «no rule filed this».** It
    /// covers a row whose reading matched none of your rules — there is no
    /// standing decision behind such a row to name — and equally a row whose
    /// fact records nothing about rules at all: everything recorded before that
    /// recording existed, and everything written without reading a row against
    /// your rules, a correction included. A rule may well have filed such a row
    /// and nobody wrote down that it did, so nothing here claims either way.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub standing_rule: Option<StandingRuleDto>,
}

/// A rule that filed the corrected row and that the correction left standing.
///
/// It is a statement and not an offer. Correcting a row and retiring the rule
/// behind it are two acts: the first says one fact was wrong, the second changes
/// what happens to every row of that shape from now on. This names the second
/// and performs no part of it — nothing here retires a rule, edits one, or asks
/// permission to.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct StandingRuleDto {
    /// The rule that filed the row.
    ///
    /// The identifier is published because it is what the act this notice does
    /// not perform takes: `DELETE /v1/classification-rules/{id}` retires a rule,
    /// and `POST /v1/classification-rules` with `replaces` set to this value
    /// rewrites one. Both are the owner's own acts, under his own credential.
    pub rule: Uuid,
    /// The version of the rule the row was filed under.
    pub version: u32,
    /// Other rows this rule filed that still count once this correction is
    /// written.
    ///
    /// Rows the same request corrects are not among them, nor are rows already
    /// retracted: the number is what retiring or rewriting the rule would leave
    /// behind, and a row that has already stopped counting is not left behind.
    pub still_filed: usize,
    /// What the correction did, and what it left alone.
    pub explanation: String,
    /// What retiring the rule or rewriting it would cost. Neither has happened.
    pub changing_it: String,
}

impl CorrectionVerdictDto {
    #[must_use]
    pub fn from_domain(row: usize, outcome: &CorrectionOutcome) -> Self {
        Self {
            verdict: VerdictDto::from_domain(row, &outcome.verdict),
            standing_rule: outcome.standing_rule.map(StandingRuleDto::from_domain),
        }
    }
}

impl StandingRuleDto {
    #[must_use]
    pub fn from_domain(standing: StandingRule) -> Self {
        Self {
            rule: standing.rule.inner(),
            version: standing.version,
            still_filed: standing.still_filed,
            explanation: CORRECTION_LEAVES_THE_RULE_STANDING.to_owned(),
            changing_it: changing_a_standing_rule_costs(standing.still_filed),
        }
    }
}

/// The one sentence for the one thing a correction does to a standing rule,
/// published from one place so that two readers of it cannot be told two
/// different things.
const CORRECTION_LEAVES_THE_RULE_STANDING: &str = "You corrected one row. The standing rule that filed it is untouched and \
     still in force, so the next row it matches will be filed the same way.";

/// What the two acts this notice does not perform would cost, as a sentence.
///
/// Composed here rather than left to the caller: the number alone does not say
/// which way it cuts, and a caller inventing the sentence for it is a second
/// author of what the owner is read out.
fn changing_a_standing_rule_costs(still_filed: usize) -> String {
    let left_behind = match still_filed {
        0 => "no other row it has already filed still counts.".to_owned(),
        1 => "the one other row it has already filed stays exactly as it is, and \
              correcting that one is an act of its own."
            .to_owned(),
        many => format!(
            "the {many} other rows it has already filed stay exactly as they are, \
             and each one you disagree with is an act of its own."
        ),
    };
    format!(
        "Retiring this rule, or rewriting it, is a separate step you take yourself, \
         and nothing here has taken it. It would change only how rows are read from \
         now on: {left_behind}"
    )
}
impl ImportCorrectionDto {
    #[must_use]
    pub fn from_domain(outcome: ImportCorrectionOutcome) -> Self {
        let preview = outcome.preview;
        Self {
            source: outcome.source.inner(),
            import: outcome.import.map(|import| import.inner()),
            affected: outcome.affected,
            already_reversed: outcome.already_reversed,
            written: outcome.written,
            preview: ImportCorrectionPreviewDto {
                from: preview.from,
                to: preview.to,
                accounts: preview
                    .accounts
                    .into_iter()
                    .map(|account| ImportCorrectionAccountDto {
                        account: account.account.inner(),
                        facts: account.facts,
                        figures: account
                            .figures
                            .into_iter()
                            .map(|figure| ImportCorrectionFigureDto {
                                currency: CurrencyDto::from_domain(figure.currency),
                                before: decimal_amount(figure.before),
                                after: decimal_amount(figure.after),
                            })
                            .collect(),
                    })
                    .collect(),
            },
            dry_run: outcome.dry_run,
        }
    }
}

/// Verdict for a single operation.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct VerdictDto {
    /// One-based operation number in the input batch.
    pub row: usize,
    pub verdict: VerdictCodeDto,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_id: Option<Uuid>,
    /// Existing event resembling a newly recorded possible duplicate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub of_event_id: Option<Uuid>,
    /// Deduplication hierarchy level that produced the possible-duplicate hint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The account concerned. Populated for reconciliation verdicts:
    /// a discrepancy without an account is an instruction to «look somewhere».
    ///
    /// Those are the two reserved codes, so in practice this field never
    /// arrives — see `VerdictCodeDto` for what reports reconciliation instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<Uuid>,
    /// The dimension for which values do not match or there is nothing to
    /// reconcile (§10.3). Carried by the same two reserved codes as
    /// `account_id`, and so never sent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dimension: Option<String>,
    /// The import session holding the row, for a row that needs an answer.
    ///
    /// The published verdict carries the question as a sentence, and a sentence
    /// is not something a caller can answer. These two identifiers are, and they
    /// are what makes the question reachable after this response is gone: the
    /// question is a stored row, not a line in a response body.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<Uuid>,
    /// The question raised about the row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question_id: Option<Uuid>,
    /// What may be said in answer to it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alternatives: Option<Vec<AnswerAlternativeDto>>,
}

/// One alternative a question offers.
///
/// Published with the question rather than assumed by the caller: an answer the
/// question does not admit is a different mistake from an answer that is wrong,
/// and only the first can be refused before anything is written.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AnswerAlternativeDto {
    /// The word to send back: `sent_to_own_account`, `received_from_own_account`,
    /// `between_own_accounts`, `paid`, `received`, `fee`, `income`, `refund`.
    pub answer: String,
    /// Whether the answer must also name one of the owner's accounts.
    pub needs_account: bool,
    /// What answering this word does to the owner's money-flow report.
    ///
    /// **This is iaam-pzm9.** The prompt says what the row leaves open — that
    /// no counterparty was named, that no direction can be read — and stopped
    /// there. It did not say what the answer decides, and the difference
    /// between two of these words is which figure of a year's money-flow report
    /// the row lands in: answering `received` where the truth is
    /// `received_from_own_account` moves the amount out of transfers between
    /// the owner's own accounts and into what came in from outside.
    ///
    /// A sentence per word rather than a longer prompt. Eight consequences in
    /// one sentence would be a mapping from a word to its effect encoded as
    /// prose, which §5 refuses for the reason that the client would have to
    /// take it apart again to show the owner one alternative; here the caller
    /// that reads the word reads its effect in the same object.
    ///
    /// Always present. An alternative whose consequence were sometimes absent
    /// would read as one that decides nothing, and every one of the eight
    /// decides something.
    pub consequence: String,
}

impl AnswerAlternativeDto {
    #[must_use]
    pub fn from_domain(shape: AnswerShape) -> Self {
        Self {
            answer: shape.code().to_owned(),
            needs_account: shape.needs_account(),
            consequence: shape.consequence().to_owned(),
        }
    }
}

impl VerdictDto {
    #[must_use]
    pub fn from_domain(row: usize, verdict: &Verdict) -> Self {
        let base = Self {
            row,
            verdict: VerdictCodeDto::from_domain(verdict),
            event_id: None,
            of_event_id: None,
            level: None,
            field: None,
            expected: None,
            actual: None,
            detail: None,
            account_id: None,
            dimension: None,
            session_id: None,
            question_id: None,
            alternatives: None,
        };
        match verdict {
            Verdict::Accepted { event } => Self {
                event_id: Some(event.inner()),
                ..base
            },
            Verdict::Provisional { event } => Self {
                event_id: Some(event.inner()),
                ..base
            },
            Verdict::PossibleDuplicate { event, of, level } => Self {
                event_id: Some(event.inner()),
                of_event_id: Some(of.inner()),
                level: Some(level.number()),
                ..base
            },
            Verdict::Discrepancy {
                event,
                account,
                dimension,
                detail,
            } => Self {
                event_id: Some(event.inner()),
                account_id: Some(account.inner()),
                dimension: Some(dimension.code().to_owned()),
                detail: Some(detail.clone()),
                ..base
            },
            Verdict::NeedsReconciliation { account, dimension } => Self {
                account_id: Some(account.inner()),
                dimension: Some(dimension.code().to_owned()),
                ..base
            },
            Verdict::Duplicate { existing } => Self {
                event_id: Some(existing.inner()),
                ..base
            },
            Verdict::NeedsClassification { question } => Self {
                detail: Some(question.clone()),
                ..base
            },
            Verdict::Unsupported { reason } => Self {
                detail: Some(reason.clone()),
                ..base
            },
            Verdict::Rejected { rejection } => Self {
                field: Some(rejection.field.clone()),
                expected: Some(rejection.expected.clone()),
                actual: Some(rejection.actual.clone()),
                ..base
            },
            Verdict::Quarantined { reason } => Self {
                detail: Some(reason.clone()),
                ..base
            },
            // `detail` carries the determination's **code**, not a sentence:
            // the sentence for it is in the published schema, and a client
            // that had to match on prose could not act on this row at all.
            Verdict::NoFact { reason } => Self {
                detail: Some(reason.clone()),
                ..base
            },
        }
    }
}

impl VerdictDto {
    /// Use the §10.1 verdict shape for a recorded category-rule batch row.
    #[must_use]
    pub fn accepted_category_rule(row: usize, rule_id: Uuid) -> Self {
        Self {
            row,
            verdict: VerdictCodeDto::Provisional,
            event_id: None,
            of_event_id: None,
            level: None,
            field: None,
            expected: None,
            actual: None,
            detail: Some(format!("category rule {rule_id} was recorded")),
            account_id: None,
            dimension: None,
            session_id: None,
            question_id: None,
            alternatives: None,
        }
    }

    /// Use the §10.1 verdict shape for a refused category-rule batch row.
    #[must_use]
    pub fn rejected_category_rule(row: usize, error: ApiError) -> Self {
        Self {
            row,
            verdict: VerdictCodeDto::Rejected,
            event_id: None,
            of_event_id: None,
            level: None,
            field: error.field,
            expected: error.expected,
            actual: error.actual,
            detail: Some(error.message),
            account_id: None,
            dimension: None,
            session_id: None,
            question_id: None,
            alternatives: None,
        }
    }

    /// Use the §10.1 verdict shape for a recorded classification-rule batch row.
    ///
    /// Carries the rule's identifier and nothing about what it would correct:
    /// `POST /v1/classification-rules/batch` deliberately computes no plan per
    /// row (see that route's own doc comment), so there is no plan here to
    /// report — the plan for the resulting rule set is
    /// `GET /v1/classification-rules/plan`, asked once after the batch lands.
    #[must_use]
    pub fn accepted_classification_rule(row: usize, rule_id: Uuid) -> Self {
        Self {
            row,
            verdict: VerdictCodeDto::Provisional,
            event_id: None,
            of_event_id: None,
            level: None,
            field: None,
            expected: None,
            actual: None,
            detail: Some(format!("classification rule {rule_id} was recorded")),
            account_id: None,
            dimension: None,
            session_id: None,
            question_id: None,
            alternatives: None,
        }
    }

    /// Use the §10.1 verdict shape for a refused classification-rule batch row.
    #[must_use]
    pub fn rejected_classification_rule(row: usize, error: ApiError) -> Self {
        Self {
            row,
            verdict: VerdictCodeDto::Rejected,
            event_id: None,
            of_event_id: None,
            level: None,
            field: error.field,
            expected: error.expected,
            actual: error.actual,
            detail: Some(error.message),
            account_id: None,
            dimension: None,
            session_id: None,
            question_id: None,
            alternatives: None,
        }
    }
}

/// A value that the system may have declined to calculate.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ComputedDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_computable: Option<NotComputableCodeDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl ComputedDto {
    fn from_dec(value: &Computed<Dec>) -> Self {
        match value {
            Computed::Value(amount) => Self {
                value: Some(amount.inner().to_string()),
                not_computable: None,
                detail: None,
            },
            Computed::NotComputable { reason } => Self {
                value: None,
                not_computable: Some(NotComputableCodeDto::from_domain(reason)),
                detail: Some(describe(reason)),
            },
        }
    }
}

fn describe(reason: &NotComputable) -> String {
    match reason {
        NotComputable::PositionNotProjected {
            account,
            instrument,
        } => format!(
            "lot history for instrument {} in account {} could not be reconstructed",
            instrument.inner(),
            account.inner()
        ),
        NotComputable::AccruedInterestUnknown {
            account,
            currency,
            instrument,
        } => format!(
            "accrued interest for bond {} in account {} ({}) is unknown",
            instrument.inner(),
            account.inner(),
            currency.code()
        ),
        NotComputable::MissingPrice { instrument } => {
            format!("no price for instrument {}", instrument.inner())
        }
        NotComputable::MissingFxRate { from, to, date } => {
            format!("no exchange rate {}→{} on {date}", from.code(), to.code())
        }
        NotComputable::QuotationBasisUnknown { instrument } => {
            format!(
                "unknown quotation basis for instrument {}",
                instrument.inner()
            )
        }
        NotComputable::QuotationBasisContradictsEvidence { instrument } => {
            format!(
                "quotation basis contradicts the evidence for instrument {}",
                instrument.inner()
            )
        }
        NotComputable::RemainingFaceUnknown { instrument } => {
            format!(
                "remaining face value is unknown for instrument {}",
                instrument.inner()
            )
        }
        NotComputable::SolverRefused { refusal } => refusal.to_string(),
        NotComputable::NoExternalFlows => "no flows crossing the perimeter boundary".into(),
        NotComputable::StateNewerThanReport { last_event, as_of } => {
            format!("snapshot contains events only up to {last_event}, report is as of {as_of}")
        }
        NotComputable::Numeric { code } => format!("arithmetic failure: {code}"),
        NotComputable::UnsupportedFinancing { account } => format!(
            "the account contains funding from outside the perimeter: {}",
            account.inner()
        ),
        NotComputable::ScheduleMissing { instrument } => {
            format!("no issue schedule for instrument {}", instrument.inner())
        }
        NotComputable::AccruedObservationMissing { instrument } => {
            format!(
                "no accrued interest observation for instrument {}",
                instrument.inner()
            )
        }
        NotComputable::CouponUndetermined { instrument } => {
            format!(
                "coupon amount is undefined for instrument {}",
                instrument.inner()
            )
        }
        NotComputable::OutsideScheduleCoverage { instrument } => {
            format!(
                "report date is outside the schedule coverage for instrument {}",
                instrument.inner()
            )
        }
        NotComputable::OverlappingScheduleCoverage { instrument } => {
            format!(
                "report date is covered by multiple schedule periods for instrument {}",
                instrument.inner()
            )
        }
        NotComputable::ExitNotExecutable => {
            "no executable exit for realising accrued interest".to_owned()
        }
        NotComputable::PrincipalUnknown { cause } => match cause {
            PrincipalUnknownReason::InitialFaceValue => "initial face value is unknown".into(),
            PrincipalUnknownReason::IndexedFaceValueToMaturity => {
                "future indexed face value to maturity is unknown".into()
            }
            PrincipalUnknownReason::QuotationConversion => {
                "face value for converting the quotation is unknown".into()
            }
        },
        NotComputable::NonPositiveDuration {
            coordinate,
            terminal_date,
        } => {
            format!("terminal date {terminal_date} is not later than coordinate {coordinate}")
        }
        NotComputable::NonPositiveInitialCapital => "initial value is not positive".into(),
        NotComputable::NegativeTerminalWealth => "terminal wealth is negative".into(),
        NotComputable::AcquisitionBasisUnknown => "historical acquisition cost is unknown".into(),
        NotComputable::AccruedInterestAtAcquisitionUnknown => {
            "accrued interest paid on acquisition is unknown".into()
        }
        NotComputable::HistoricalReceiptsUnknown => "historical receipts are unknown".into(),
        NotComputable::CohortGap { gap } => gap.to_string(),
        NotComputable::CurrencyMismatch { expected, actual } => {
            format!(
                "currencies do not match: {} and {}",
                expected.code(),
                actual.code()
            )
        }
        NotComputable::CurrencyFormulaUnknown { instrument } => {
            format!(
                "bond {instrument:?} payment currencies do not share a single obligation currency"
            )
        }
        NotComputable::ExpenseUnknown => "expense is unknown".into(),
    }
}

/// Printing an approximate value.
///
/// `f64` cannot be printed as-is: the final digits of binary floating
/// point are noise, not the result, and vary between platforms.
/// Eight decimal places are four orders of magnitude more precise than the solver tolerance (1e-9
/// on the NPV residual) and exactly as precise as a rate can meaningfully be:
/// 0,00000001 is one millionth of a percentage point per annum.
fn format_rate(value: f64) -> String {
    let scaled = (value * 1e8).round();
    // −0 and 0 are the same number, but are printed differently.
    let normalized = if scaled == 0.0 { 0.0 } else { scaled / 1e8 };
    format!("{normalized:.8}")
}

/// A rate of return together with the solver policy.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RateDto {
    /// The rate as a decimal fraction. An approximate value: it does not enter
    /// into monetary identities (§6.6).
    pub value: String,
    pub error_bound: String,
    pub iterations: u32,
    pub day_count: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_computable: Option<NotComputableCodeDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// A calculated monetary value together with its currency.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CalcMoneyDto {
    /// The calculated decimal value as a string.
    pub value: String,
    pub currency: CurrencyDto,
}

impl CalcMoneyDto {
    pub(crate) fn from_domain(value: &iaam_core::money::CalcMoney) -> Self {
        Self {
            value: value.value().inner().to_string(),
            currency: CurrencyDto::from_domain(value.currency()),
        }
    }
}

/// A calculated monetary value that may not be computable.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ComputedCalcMoneyDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<CalcMoneyDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_computable: Option<NotComputableCodeDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl ComputedCalcMoneyDto {
    fn from_domain(value: &Computed<iaam_core::money::CalcMoney>) -> Self {
        match value {
            Computed::Value(amount) => Self {
                value: Some(CalcMoneyDto::from_domain(amount)),
                not_computable: None,
                detail: None,
            },
            Computed::NotComputable { reason } => Self {
                value: None,
                not_computable: Some(NotComputableCodeDto::from_domain(reason)),
                detail: Some(describe(reason)),
            },
        }
    }
}

/// One expected payment in the zero-reinvestment scenario.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ExpectedPostingDto {
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub date: Date,
    pub amount: CalcMoneyDto,
    pub kind: PostingKindDto,
}

impl ExpectedPostingDto {
    fn from_domain(value: &ExpectedPosting) -> Self {
        Self {
            date: value.date,
            amount: CalcMoneyDto::from_domain(&value.amount),
            kind: PostingKindDto::from_domain(value.kind),
        }
    }
}

/// Expected payment type.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PostingKindDto {
    Coupon,
    PrincipalReturn,
    OfferSettlement,
}

impl PostingKindDto {
    fn from_domain(value: PostingKind) -> Self {
        match value {
            PostingKind::Coupon => Self::Coupon,
            PostingKind::PrincipalReturn => Self::PrincipalReturn,
            PostingKind::OfferSettlement => Self::OfferSettlement,
        }
    }
}

const ZERO_REINVESTMENT_NOTE: &str = "Coupons received and principal repayments are assumed to be held until the end of the term without earning a return; if they are spent or reinvested, there is no single terminal capital figure — only the payment schedule and IRR remain.";
/// Five quantities from §7.1 for a single scenario.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ZeroReinvestmentMetricsDto {
    pub postings: Vec<ExpectedPostingDto>,
    pub terminal_wealth: CalcMoneyDto,
    pub surplus: CalcMoneyDto,
    pub hpr: ComputedDto,
    pub cagr_0r: RateDto,
    /// Coupons received and principal repayments are assumed to be held until the end
    /// of the term without earning a return; if they are spent or reinvested,
    /// there is no single terminal capital figure — only the payment schedule
    /// and IRR remain.
    pub zero_reinvestment_assumed: bool,
    /// Explanation of the assumption shown alongside the calculated quantities.
    pub zero_reinvestment_note: String,
    /// Pre-tax series; tax policy will be added in E5.
    pub pre_tax: bool,
}

impl ZeroReinvestmentMetricsDto {
    fn from_domain(value: &ZeroReinvestmentMetrics) -> Self {
        Self {
            postings: value
                .postings
                .iter()
                .map(ExpectedPostingDto::from_domain)
                .collect(),
            terminal_wealth: CalcMoneyDto::from_domain(&value.terminal_wealth),
            surplus: CalcMoneyDto::from_domain(&value.surplus),
            hpr: ComputedDto::from_dec(&value.hpr),
            cagr_0r: rate_dto(&value.cagr_0r, "act/365"),
            zero_reinvestment_assumed: value.zero_reinvestment_assumed,
            zero_reinvestment_note: ZERO_REINVESTMENT_NOTE.to_owned(),
            pre_tax: value.pre_tax,
        }
    }
}

/// Scenario metrics that may not be fully computable.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ComputedZeroReinvestmentMetricsDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<ZeroReinvestmentMetricsDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_computable: Option<NotComputableCodeDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl ComputedZeroReinvestmentMetricsDto {
    fn from_domain(value: &Computed<ZeroReinvestmentMetrics>) -> Self {
        match value {
            Computed::Value(metrics) => Self {
                value: Some(ZeroReinvestmentMetricsDto::from_domain(metrics)),
                not_computable: None,
                detail: None,
            },
            Computed::NotComputable { reason } => Self {
                value: None,
                not_computable: Some(NotComputableCodeDto::from_domain(reason)),
                detail: Some(describe(reason)),
            },
        }
    }
}

/// Scenario of holding to maturity or tendering under a put offer.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OfferChoiceDto {
    HoldToMaturity,
    ExerciseAtOffer { window: Uuid },
}

impl OfferChoiceDto {
    fn from_domain(value: &OfferChoice) -> Self {
        match value {
            OfferChoice::HoldToMaturity => Self::HoldToMaturity,
            OfferChoice::ExerciseAtOffer { window } => Self::ExerciseAtOffer { window: window.0 },
        }
    }
}

/// Rate label on the prospective coordinate.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum IrrLabelDto {
    YieldToMaturity,
    YieldToOffer,
}

impl IrrLabelDto {
    fn from_domain(value: IrrLabel) -> Self {
        match value {
            IrrLabel::YieldToMaturity => Self::YieldToMaturity,
            IrrLabel::YieldToOffer => Self::YieldToOffer,
        }
    }
}

/// Prospective metric from the reporting date.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ProspectiveMetricDto {
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub as_of: Date,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub terminal_date: Date,
    pub c0: ComputedCalcMoneyDto,
    pub metrics: ComputedZeroReinvestmentMetricsDto,
    pub irr: RateDto,
    pub irr_label: IrrLabelDto,
}

impl ProspectiveMetricDto {
    fn from_domain(value: &ProspectiveMetric) -> Self {
        Self {
            as_of: value.as_of,
            terminal_date: value.terminal_date,
            c0: ComputedCalcMoneyDto::from_domain(&value.c0),
            metrics: ComputedZeroReinvestmentMetricsDto::from_domain(&value.metrics),
            irr: rate_dto(&value.irr, "act/365"),
            irr_label: IrrLabelDto::from_domain(value.irr_label),
        }
    }
}

/// Lifetime metric for a single cohort.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct LifetimeCohortMetricDto {
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub acquired: Date,
    pub quantity: String,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub terminal_date: Date,
    pub c0: ComputedCalcMoneyDto,
    pub metrics: ComputedZeroReinvestmentMetricsDto,
    /// Historical IRR is unavailable because past payments are aggregated
    /// without dates.
    pub irr_absent_because: String,
}

impl LifetimeCohortMetricDto {
    fn from_domain(value: &LifetimeCohortMetric) -> Self {
        Self {
            acquired: value.acquired.inner(),
            quantity: value.quantity.0.inner().to_string(),
            terminal_date: value.terminal_date,
            c0: ComputedCalcMoneyDto::from_domain(&value.c0),
            metrics: ComputedZeroReinvestmentMetricsDto::from_domain(&value.metrics),
            irr_absent_because: value.irr_absent_because.to_owned(),
        }
    }
}

/// Metrics for a single bond position under a single scenario.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct BondScenarioResultDto {
    pub choice: OfferChoiceDto,
    pub prospective: ProspectiveMetricDto,
    pub lifetime: ComputedLifetimeCohortMetricsDto,
}

impl BondScenarioResultDto {
    fn from_domain(value: &BondScenarioResult) -> Self {
        Self {
            choice: OfferChoiceDto::from_domain(&value.choice),
            prospective: ProspectiveMetricDto::from_domain(&value.prospective),
            lifetime: ComputedLifetimeCohortMetricsDto::from_domain(&value.lifetime),
        }
    }
}

/// Lifetime metrics may be entirely unavailable because of a gap in the history.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ComputedLifetimeCohortMetricsDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<Vec<LifetimeCohortMetricDto>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_computable: Option<NotComputableCodeDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl ComputedLifetimeCohortMetricsDto {
    fn from_domain(value: &Computed<Vec<LifetimeCohortMetric>>) -> Self {
        match value {
            Computed::Value(cohorts) => Self {
                value: Some(
                    cohorts
                        .iter()
                        .map(LifetimeCohortMetricDto::from_domain)
                        .collect(),
                ),
                not_computable: None,
                detail: None,
            },
            Computed::NotComputable { reason } => Self {
                value: None,
                not_computable: Some(NotComputableCodeDto::from_domain(reason)),
                detail: Some(describe(reason)),
            },
        }
    }
}

/// Metrics for all scenarios of a single bond position.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct BondPositionMetricsDto {
    pub account: Uuid,
    pub instrument: Uuid,
    pub scenarios: Vec<BondScenarioResultDto>,
}

impl BondPositionMetricsDto {
    fn from_domain(value: &iaam_core::returns::BondPositionMetrics) -> Self {
        Self {
            account: value.account.inner(),
            instrument: value.instrument.inner(),
            scenarios: value
                .scenarios
                .iter()
                .map(BondScenarioResultDto::from_domain)
                .collect(),
        }
    }
}

fn rate_dto(
    value: &Computed<iaam_core::numeric::xirr::RateOutcome>,
    fallback_day_count: &str,
) -> RateDto {
    match value {
        Computed::Value(outcome) => RateDto {
            value: format_rate(outcome.rate().value()),
            error_bound: format_rate(outcome.rate().error_bound()),
            iterations: outcome.rate().iterations(),
            day_count: outcome.day_count().code().to_owned(),
            not_computable: None,
            detail: None,
        },
        Computed::NotComputable { reason } => RateDto {
            value: String::new(),
            error_bound: String::new(),
            iterations: 0,
            day_count: fallback_day_count.to_owned(),
            not_computable: Some(NotComputableCodeDto::from_domain(reason)),
            detail: Some(describe(reason)),
        },
    }
}

/// Selected position price with policy conclusions and provenance.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SelectedPriceDto {
    pub instrument: Uuid,
    pub price: String,
    pub currency: CurrencyDto,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub trade_date: Date,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<String>,
    pub executability: String,
    pub selection: PriceSelectionDto,
    pub freshness: PriceFreshnessDto,
    pub provenance: PriceProvenanceDto,
}

/// Method by which the policy selected the observation.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PriceSelectionDto {
    AsObserved,
    CarriedForward {
        #[serde(with = "iso_date")]
        #[schema(value_type = String, format = Date)]
        observed_on: Date,
        days: u16,
    },
    LegacyDerived {
        quality: String,
    },
}

/// Freshness of the selected observation relative to the policy threshold.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PriceFreshnessDto {
    Fresh,
    Stale { days: u16 },
}

/// Origin of the selected observation.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PriceOriginDto {
    Market { venue: String, price_kind: String },
    ReportParsed { source: Uuid },
    OwnerAsserted,
}

/// Unit in which the source quoted the price.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum QuotationBasisDto {
    MoneyPerUnit,
    PercentOfRemainingFace,
    /// The source did not establish the basis: this row's price is not
    /// converted into money.
    #[default]
    Unknown,
}

impl QuotationBasisDto {
    #[must_use]
    pub const fn from_domain(basis: QuotationBasis) -> Self {
        match basis {
            QuotationBasis::MoneyPerUnit => Self::MoneyPerUnit,
            QuotationBasis::PercentOfRemainingFace => Self::PercentOfRemainingFace,
            QuotationBasis::Unknown => Self::Unknown,
        }
    }
}

/// Status indicating whether the recorded price basis has been established.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum QuotationBasisStatusDto {
    Proven,
    Contradicts,
    NotProven,
}

impl QuotationBasisStatusDto {
    #[must_use]
    pub const fn from_domain(
        status: iaam_app::scenarios::market_reference::QuotationBasisStatus,
    ) -> Self {
        match status {
            iaam_app::scenarios::market_reference::QuotationBasisStatus::Proven => Self::Proven,
            iaam_app::scenarios::market_reference::QuotationBasisStatus::Contradicts => {
                Self::Contradicts
            }
            iaam_app::scenarios::market_reference::QuotationBasisStatus::NotProven => {
                Self::NotProven
            }
        }
    }
}

/// Selection basis: source type, venue, versions and both thresholds.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PriceProvenanceDto {
    pub price_kind: Option<String>,
    pub origin: PriceOriginDto,
    pub venue: Option<String>,
    #[serde(default)]
    pub quotation_basis: QuotationBasisDto,
    #[serde(default)]
    pub basis_evidence: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<String>,
    pub valuation_policy_version: u32,
    pub source_priority_version: u32,
    pub carry_forward_limit: u16,
    pub price_max_age: u16,
}

/// Position valued using the selected observation.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct EvaluatedPositionDto {
    pub account: Uuid,
    pub instrument: Uuid,
    pub quantity: String,
    pub price: SelectedPriceDto,
}

/// Position without a selected price and the reason for rejection.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UncoveredPositionDto {
    pub account: Uuid,
    pub instrument: Uuid,
    pub reason: String,
}

/// Position that retained its previous computed quality.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct LegacyDerivedPositionDto {
    pub account: Uuid,
    pub instrument: Uuid,
    pub quality: String,
}

/// Price coverage without a fabricated percentage of value.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PositionCoverageDto {
    pub evaluated_positions: u32,
    pub total_positions: u32,
    pub selected: Vec<EvaluatedPositionDto>,
    pub uncovered: Vec<UncoveredPositionDto>,
    pub legacy_derived: Vec<LegacyDerivedPositionDto>,
}

/// Executability proportions by value of valued positions.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ExecutabilitySharesDto {
    pub evaluated_positions_value: String,
    pub executable: String,
    pub indicative_previous_close: String,
    pub unknown: String,
}

/// Monetary amount with an explicit knowledge qualifier.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AmountQualificationDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    pub qualification: String,
}

/// Estimate before exit costs and tax.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct LiquidationEstimateDto {
    pub value_before_exit_costs_and_tax: ComputedDto,
    pub executability: ExecutabilitySharesDto,
    pub exit_costs: AmountQualificationDto,
    pub tax: AmountQualificationDto,
    pub accrued_interest_payable_on_termination: ComputedDto,
}
/// Bond position attributes (§5.1).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct BondPositionAttributesDto {
    pub account: Uuid,
    pub instrument: Uuid,
    pub accrued_interest: ComputedDto,
    pub accrued_interest_payable_on_termination: ComputedDto,
    #[serde(
        default,
        with = "iso_date::option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<String>, format = Date)]
    pub next_posting_date: Option<Date>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_principal_return_finality: Option<String>,
}
/// Shares of portfolio value by confidence level (§10.5).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct NavCoverageDto {
    pub accepted_independent: String,
    /// Share of NAV where an assertion the owner made himself is what the
    /// journal was reconciled against.
    ///
    /// A balance he names is not a second, independent source confirming a
    /// figure — it is the thing being checked. Agreement between the journal
    /// and what he stated gives this share rather than `accepted_independent`,
    /// and it must never be reported as independently confirmed: he usually
    /// remembers the balance from the same application the statement came
    /// from, so the two agreeing proves less than a second source would.
    pub accepted_internal: String,
    pub provisional: String,
    pub discrepant: String,
}

/// Data quality block (§10.5).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DataQualityDto {
    pub status: DataQualityStatusDto,
    pub nav_coverage: NavCoverageDto,
    pub position_coverage: PositionCoverageDto,
    pub executability: ExecutabilitySharesDto,
    /// What is wrong with the data behind these figures, one sentence per
    /// finding, in this system's words and naming accounts and instruments by
    /// identifier — so an entry is conveyed to the owner and never read out as
    /// it stands.
    ///
    /// **Two of them look alike and must never be reported alike.** A payment
    /// that «has not been confirmed» is a defect: the security was held, the
    /// waiting period has expired, and no crediting fact is in the journal.
    /// Tell him the day, the instrument, the account and what kind of payment
    /// it was, and ask him for the statement covering that period. A payment
    /// that «cannot be reconciled» is missing evidence, and no conclusion
    /// follows from it: it is not a claim that money **went missing**, and
    /// where the journal simply begins after the payment nothing is wrong at
    /// all. The first is something he can repair; the second is something the
    /// system cannot check, and saying so is the whole of it.
    ///
    /// **Payments that cannot be reconciled for one account and instrument
    /// arrive as one entry**, carrying a count and the first and last dates,
    /// because one act repairs the cause of all of them. It is put to him once
    /// and not expanded back into a list of dates.
    pub material_issues: Vec<String>,
}

impl DataQualityDto {
    fn from_domain(quality: &DataQuality) -> Self {
        Self {
            status: DataQualityStatusDto::from_domain(&quality.status),
            nav_coverage: NavCoverageDto {
                accepted_independent: quality
                    .nav_coverage
                    .accepted_independent
                    .inner()
                    .to_string(),
                accepted_internal: quality.nav_coverage.accepted_internal.inner().to_string(),
                provisional: quality.nav_coverage.provisional.inner().to_string(),
                discrepant: quality.nav_coverage.discrepant.inner().to_string(),
            },
            position_coverage: PositionCoverageDto::from_domain(&quality.position_coverage),
            executability: ExecutabilitySharesDto::from_domain(&quality.executability),
            material_issues: quality.material_issues.iter().map(issue).collect(),
        }
    }
}

impl PositionCoverageDto {
    fn from_domain(coverage: &PositionCoverage) -> Self {
        Self {
            evaluated_positions: coverage.evaluated_positions,
            total_positions: coverage.total_positions,
            selected: coverage
                .selected
                .iter()
                .map(EvaluatedPositionDto::from_domain)
                .collect(),
            uncovered: coverage
                .uncovered
                .iter()
                .map(UncoveredPositionDto::from_domain)
                .collect(),
            legacy_derived: coverage
                .legacy_derived
                .iter()
                .map(LegacyDerivedPositionDto::from_domain)
                .collect(),
        }
    }
}

impl EvaluatedPositionDto {
    fn from_domain(position: &EvaluatedPosition) -> Self {
        Self {
            account: position.account.inner(),
            instrument: position.instrument.inner(),
            quantity: position.quantity.0.inner().to_string(),
            price: SelectedPriceDto::from_domain(&position.price),
        }
    }
}

impl UncoveredPositionDto {
    fn from_domain(position: &UncoveredPosition) -> Self {
        Self {
            account: position.account.inner(),
            instrument: position.instrument.inner(),
            reason: uncovered_reason(&position.reason).to_owned(),
        }
    }
}

impl LegacyDerivedPositionDto {
    fn from_domain(position: &iaam_core::returns::LegacyDerivedPosition) -> Self {
        Self {
            account: position.account.inner(),
            instrument: position.instrument.inner(),
            quality: position.quality.code().to_owned(),
        }
    }
}

impl SelectedPriceDto {
    fn from_domain(price: &SelectedPrice) -> Self {
        Self {
            instrument: price.candidate.instrument.inner(),
            price: price.candidate.price.inner().to_string(),
            currency: CurrencyDto::from_domain(price.candidate.currency),
            trade_date: price.candidate.trade_date,
            observed_at: format_timestamp(price.candidate.observed_at),
            executability: executability(price.candidate.executability).to_owned(),
            selection: PriceSelectionDto::from_domain(price.selection),
            freshness: PriceFreshnessDto::from_domain(price.freshness),
            provenance: PriceProvenanceDto::from_domain(&price.provenance),
        }
    }
}

impl PriceSelectionDto {
    fn from_domain(selection: PriceSelection) -> Self {
        match selection {
            PriceSelection::AsObserved => Self::AsObserved,
            PriceSelection::CarriedForward { observed_on, days } => {
                Self::CarriedForward { observed_on, days }
            }
            PriceSelection::LegacyDerived { quality } => Self::LegacyDerived {
                quality: quality.code().to_owned(),
            },
        }
    }
}

impl PriceFreshnessDto {
    fn from_domain(freshness: PriceFreshness) -> Self {
        match freshness {
            PriceFreshness::Fresh => Self::Fresh,
            PriceFreshness::Stale { days } => Self::Stale { days },
        }
    }
}

impl PriceProvenanceDto {
    fn from_domain(provenance: &PriceProvenance) -> Self {
        Self {
            price_kind: provenance.price_kind.clone(),
            origin: PriceOriginDto::from_domain(&provenance.origin),
            venue: provenance.venue.clone(),
            quotation_basis: QuotationBasisDto::from_domain(provenance.quotation_basis),
            basis_evidence: (!provenance.basis_evidence.is_empty())
                .then(|| provenance.basis_evidence.clone()),
            observed_at: format_timestamp(provenance.observed_at),
            valuation_policy_version: provenance.valuation_policy_version,
            source_priority_version: provenance.source_priority_version,
            carry_forward_limit: provenance.carry_forward_limit,
            price_max_age: provenance.price_max_age,
        }
    }
}

impl PriceOriginDto {
    fn from_domain(origin: &PriceOrigin) -> Self {
        match origin {
            PriceOrigin::Market { venue, kind } => Self::Market {
                venue: venue.board.clone(),
                price_kind: match kind {
                    iaam_core::valuation::PriceKind::Close => "close",
                    iaam_core::valuation::PriceKind::LegalClose => "legal_close",
                    iaam_core::valuation::PriceKind::WeightedAverage => "weighted_average",
                    iaam_core::valuation::PriceKind::MarketPrice2 => "market_price_2",
                    iaam_core::valuation::PriceKind::MarketPrice3 => "market_price_3",
                    iaam_core::valuation::PriceKind::AdmittedQuote => "admitted_quote",
                }
                .to_owned(),
            },
            PriceOrigin::ReportParsed { source } => Self::ReportParsed {
                source: source.inner(),
            },
            PriceOrigin::OwnerAsserted => Self::OwnerAsserted,
        }
    }
}

impl ExecutabilitySharesDto {
    fn from_domain(shares: &ExecutabilityShares) -> Self {
        Self {
            evaluated_positions_value: shares.evaluated_positions_value.inner().to_string(),
            executable: shares.executable.inner().to_string(),
            indicative_previous_close: shares.indicative_previous_close.inner().to_string(),
            unknown: shares.unknown.inner().to_string(),
        }
    }
}

impl AmountQualificationDto {
    fn from_domain(amount: AmountQualification) -> Self {
        match amount {
            AmountQualification::Known(value) => Self {
                value: Some(value.inner().to_string()),
                qualification: "known".to_owned(),
            },
            AmountQualification::Unknown => Self {
                value: None,
                qualification: "unknown".to_owned(),
            },
        }
    }
}

impl LiquidationEstimateDto {
    fn from_domain(estimate: &LiquidationEstimate) -> Self {
        Self {
            value_before_exit_costs_and_tax: ComputedDto::from_dec(
                &estimate.value_before_exit_costs_and_tax,
            ),
            executability: ExecutabilitySharesDto::from_domain(&estimate.executability),
            exit_costs: AmountQualificationDto::from_domain(estimate.exit_costs),
            tax: AmountQualificationDto::from_domain(estimate.tax),
            accrued_interest_payable_on_termination: ComputedDto::from_dec(
                &estimate.accrued_interest_payable_on_termination,
            ),
        }
    }
}

impl BondPositionAttributesDto {
    fn from_domain(attributes: &BondPositionAttributes) -> Self {
        Self {
            account: attributes.account.0,
            instrument: attributes.instrument.0,
            accrued_interest: ComputedDto::from_dec(&attributes.accrued_interest),
            accrued_interest_payable_on_termination: ComputedDto::from_dec(
                &attributes.accrued_interest_payable_on_termination,
            ),
            next_posting_date: attributes.next_posting_date,
            next_principal_return_finality: attributes
                .next_principal_return_finality
                .map(principal_return_finality),
        }
    }
}

fn principal_return_finality(value: iaam_core::bond::finality::PrincipalReturnFinality) -> String {
    match value {
        iaam_core::bond::finality::PrincipalReturnFinality::Final => "final",
        iaam_core::bond::finality::PrincipalReturnFinality::Partial => "partial",
        iaam_core::bond::finality::PrincipalReturnFinality::Unknown => "unknown",
    }
    .to_owned()
}

fn format_timestamp(value: Option<OffsetDateTime>) -> Option<String> {
    value.map(|value| {
        value
            .format(&time::format_description::well_known::Rfc3339)
            .expect("provenance timestamp should be formattable")
    })
}

fn executability(value: SourceExecutability) -> &'static str {
    match value {
        SourceExecutability::Executable => "executable",
        SourceExecutability::IndicativePreviousClose => "indicative_previous_close",
        SourceExecutability::Unknown => "unknown",
    }
}

fn uncovered_reason(value: &iaam_core::returns::UncoveredReason) -> &'static str {
    match value {
        iaam_core::returns::UncoveredReason::NoObservation => "no_observation",
        iaam_core::returns::UncoveredReason::TooOld => "too_old",
        iaam_core::returns::UncoveredReason::AmbiguousVenue => "ambiguous_venue",
        iaam_core::returns::UncoveredReason::AmbiguousCandidate => "ambiguous_candidate",
        iaam_core::returns::UncoveredReason::IncompatibleUnits => "incompatible_units",
        iaam_core::returns::UncoveredReason::NotComputable { reason } => reason.code(),
    }
}

fn posting_kind(value: iaam_core::rules::PostingKind) -> &'static str {
    match value {
        iaam_core::rules::PostingKind::Coupon => "coupon",
        iaam_core::rules::PostingKind::PrincipalReturn => "principal_return",
        iaam_core::rules::PostingKind::OfferSettlement => "offer_settlement",
    }
}

fn issue(value: &MaterialIssue) -> String {
    match value {
        MaterialIssue::PositionNotProjected {
            account,
            instrument,
        } => describe(&NotComputable::PositionNotProjected {
            account: *account,
            instrument: *instrument,
        }),
        MaterialIssue::CashNotProjected {
            account,
            currency,
            instrument,
        } => describe(&NotComputable::AccruedInterestUnknown {
            account: *account,
            currency: *currency,
            instrument: *instrument,
        }),
        MaterialIssue::RestoredWithoutBasis { account } => format!(
            "account {} was reconstructed without a documented value",
            account.inner()
        ),
        MaterialIssue::AmortisationAllocationUnknown {
            account,
            instrument,
        } => format!(
            "the amortisation allocation share for instrument {} in account {} could not be derived: load a verified issue schedule",
            instrument.inner(),
            account.inner()
        ),
        MaterialIssue::CrossCurrencyProceeds {
            account,
            instrument,
        } => format!(
            "instrument {} in account {} was paid out in a currency other than the cost basis: the realised result is not computed, the quantity and the cash are",
            instrument.inner(),
            account.inner()
        ),
        MaterialIssue::NegativeCash { account, currency } => format!(
            "negative balance in account {} in {}",
            account.inner(),
            currency.code()
        ),
        MaterialIssue::HistoryStartsAt { date } => format!("history starts on {date}"),
        MaterialIssue::NoIndependentSource { account, dimension } => format!(
            "account {} has no independent confirmation of the {} measurement",
            account.inner(),
            dimension.code()
        ),
        MaterialIssue::Discrepancy { account, dimension } => format!(
            "account {} reconciliation for measurement {} does not balance",
            account.inner(),
            dimension.code()
        ),
        MaterialIssue::UnsupportedFinancing { account } => format!(
            "account {} contains funding outside the perimeter",
            account.inner()
        ),
        MaterialIssue::OfferWindowUnresolved { submission } => format!(
            "offer request {} refers to an unknown window",
            submission.inner()
        ),
        MaterialIssue::ScheduledPostingNotReceived {
            account,
            instrument,
            date,
            kind,
        } => format!(
            "payment {} for instrument {} in account {} for {} has not been confirmed",
            posting_kind(*kind),
            instrument.inner(),
            account.inner(),
            date
        ),
        MaterialIssue::ScheduledPostingUnverifiable {
            account,
            instrument,
            date,
            kind,
            reason,
        } => format!(
            "payment {} for instrument {} in account {} for {} cannot be reconciled: {}",
            posting_kind(*kind),
            instrument.inner(),
            account.inner(),
            date,
            reason.code()
        ),
        MaterialIssue::ScheduledPostingsUnverifiable {
            account,
            instrument,
            kind,
            reason,
            count,
            first_date,
            last_date,
        } => format!(
            "the {count} payments of type {} for instrument {} in account {} from {first_date} to {last_date} cannot be reconciled: {}",
            posting_kind(*kind),
            instrument.inner(),
            account.inner(),
            reason.code()
        ),
        MaterialIssue::AccruedInterestMismatch {
            instrument,
            computed,
            computed_currency,
            observed,
            observed_currency,
            quantity,
            date,
        } => format!(
            "accrued coupon interest for instrument {} differs: calculated {} {} versus observed {} {} for quantity {} on {}",
            instrument.inner(),
            computed.inner(),
            computed_currency.code(),
            observed.inner(),
            observed_currency.code(),
            quantity.0.inner(),
            date
        ),
    }
}

/// What would have to be true for a report's figures to be complete, and which
/// of those things are not.
///
/// **First in every report that carries it**, before the accounts, the
/// currencies and the population. A caveat published after the figures has
/// already lost to the reader who stopped at the figures — which is the
/// difficulty this block answers: `population` was the last
/// top-level field of the balances answer, and a run that read `covered=3,
/// outside=15` as an ordinary complete result never got that far.
///
/// **There is no score here.** No number, no percentage, no grade. A confidence
/// figure is an opinion the owner cannot check — the reason `PairingEvidenceDto`
/// publishes the fields two legs agree on rather than a match score. What is
/// published is a list of specific caveats, each naming one thing and the field
/// of this same response that states it in full.
///
/// **It is never a second source of truth.** Every caveat's `see` points at the
/// field that already says the same thing, and its `detail` is a constant of its
/// kind with nothing interpolated into it: a summary that restated an amount
/// could restate it wrongly, and then the report would contradict itself. The
/// whole register is computed in the core, from the values the response
/// publishes, for the same reason.
///
/// A caveat is not an error and does not make the figures wrong. It says what
/// they are an answer about. `complete: true` beside an empty `caveats` is the
/// statement that nothing known is missing.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ConfidenceDto {
    /// Which of the four goals this report answers: `asset_snapshot`,
    /// `money_flow`, `returns` or `reconciliation`.
    ///
    /// The same four names the outstanding-work queue grades its items by, so a
    /// caller holding a report with caveats can ask the queue what closes them.
    pub goal: String,
    /// The amount and proportion of outflows left without a category, by
    /// currency, before the report's figures.
    ///
    /// **Empty carries two meanings, and the `goal` above says which.** On
    /// `money_flow` it means every outflow is decomposed. On the other three it
    /// means this report does not decompose outflows at all — and a reader who
    /// took it for the first would conclude that a snapshot or a return accounts
    /// for spending it never looked at. That is the mistake this field exists to
    /// stop, so it must not be made by the field itself.
    ///
    /// It lives here rather than on the money-flow report because a caller reads
    /// one register to learn what a report is short of, and a second place to
    /// look for incompleteness is what this register exists to prevent.
    pub undecomposed_outflows: Vec<UndecomposedOutflowShareDto>,
    /// Whether everything that would have to be true for these figures to be
    /// complete is true.
    ///
    /// Exactly `caveats == []`, and derived from it rather than stated beside
    /// it: there is no way to build this block asserting completeness over a
    /// non-empty register.
    ///
    /// Bounded by what the report can see. Every caveat is read off a
    /// computation the report itself performed, so `true` says "nothing the
    /// fold could check is missing" — and for the population half of the
    /// register, what the fold can check is the accounts this instance has been
    /// told about. See `population.known_account_coverage`.
    pub complete: bool,
    /// The specific things that are not. Always present; empty exactly when
    /// `complete` is true.
    pub caveats: Vec<CaveatDto>,
}

/// The undecomposed outflow share, derived from the money-flow fold.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UndecomposedOutflowShareDto {
    pub currency: CurrencyDto,
    pub count: u64,
    pub amount: AmountDto,
    pub total_outflow: AmountDto,
    /// `amount / total_outflow`, or `null` when the denominator is zero.
    pub proportion: Option<String>,
}

impl UndecomposedOutflowShareDto {
    fn from_domain(share: &iaam_core::report::confidence::UndecomposedShare) -> Self {
        let proportion = if share.total_outflow.is_zero() {
            None
        } else {
            share
                .amount
                .to_calc_dec()
                .inner()
                .checked_div(share.total_outflow.to_calc_dec().inner())
                .map(|ratio| ratio.normalize().to_string())
        };
        Self {
            currency: CurrencyDto::from_domain(share.currency),
            count: share.count,
            amount: AmountDto::from_money(share.amount),
            total_outflow: AmountDto::from_money(share.total_outflow),
            proportion,
        }
    }
}

/// One specific, checkable thing a report's figures do not account for.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CaveatDto {
    /// What sort of gap this is — `account_in_no_scope`,
    /// `account_in_another_scope`, `account_ruled_outside`, `running_cash_sum`,
    /// `cash_not_projected`, `period_reports_refused`, `undecomposed_movements`,
    /// `unexplained_cash_change`, `unpriced_position`, `holding_not_valued`,
    /// `position_facts_missing`, `securities_value_asserted`,
    /// `retired_account_not_empty`, `terminal_value_not_computed`,
    /// `return_not_computed`.
    ///
    /// A closed set. Every one of them is read off a computation the report
    /// already performs: nothing here folds the journal a second time.
    pub kind: String,
    /// What the caveat is about. Identifiers only — the title, the amount and
    /// the dates live at `see`.
    pub subject: CaveatSubjectDto,
    /// What this kind of caveat means, in one sentence. Constant for the kind:
    /// no figure of this report is interpolated into it.
    pub detail: String,
    /// The field of **this same response** that states the fact in full, as a
    /// path through the answer: `[]` stands for every element of an array, and
    /// `subject` says which element. Read it instead of believing this block.
    pub see: String,
    /// What to call about it. Always present; **empty means nothing in this API
    /// acts on this kind of gap**, which is a decision and not an omission.
    ///
    /// The other half of `see`: `see` is where to check the fact, this is where
    /// to act on it. Before it, a client that read `complete: false` had to
    /// fetch `/v1/actions` and filter it by `goal` — which answers "what stands
    /// between me and this whole report", not "what removes this line" — and a
    /// run through the flow shows an agent doing exactly that and still hunting
    /// through separate sections.
    ///
    /// Addressed the way an action's target is, through the same catalogue and
    /// against the same completed contract, so one reader serves both. What it
    /// does **not** carry is a `request`: the preset fields and the missing ones
    /// depend on the account, the interval and what the owner has already said,
    /// and only the outstanding-work queue computes them. A caveat says which
    /// call; `/v1/actions` says how to fill it in.
    ///
    /// One call does not always empty a caveat — a caveat is one line per
    /// account, currency or instrument, and closing it may take more than one
    /// fact. `see` remains the check.
    ///
    /// **These are this caveat's remedies and no other's.** One account
    /// routinely stands under two caveats at once — a retired account whose
    /// figures are not all zero usually carries `running_cash_sum` beside
    /// `retired_account_not_empty` — and the calls listed here close the line
    /// they are listed on. Reaching for the neighbouring line's remedy does not
    /// fail loudly, because the two are not the same kind of fact: an
    /// owner-balance assertion is checked against the fold rather than added to
    /// it, so recording one where the opening of the account was what was
    /// missing relabels the figure instead of removing it, and both lines stay
    /// standing. Take the calls from the caveat whose `kind` and `subject` name
    /// the gap you mean to close.
    pub closed_by: Vec<ClosingOperationDto>,
}

/// One operation, addressed against the completed contract.
///
/// Two fields publish it, and the same code reads both: a caveat's `closed_by`,
/// where it names a remedy, and a report standing's `answered_by`, where it names
/// the call that produces that report.
///
/// `ResolutionOptionDto` without the `request`, and spelled identically in every
/// field they share so that a client reading an action's target reads this with
/// the same code. The request plan is what the two genuinely differ on: the
/// queue holds an account and an interval and can preset fields from them, and
/// a caveat kind holds nothing but its own identity.
///
/// `requiredScope` is shared for the same reason it exists on a resolution:
/// it tells a caller the floor the transport checks before reading the request.
/// The caveat and the queue name the same operation sets, so the client can
/// apply one scope filter to both without inventing a second authority rule.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ClosingOperationDto {
    #[serde(rename = "operationId")]
    pub operation_id: String,
    pub method: String,
    pub path: String,
    /// The component schema the call's body answers to. Absent for a call that
    /// takes no body — see [`crate::action_catalog::ActionOperation`].
    #[serde(rename = "requestSchema", skip_serializing_if = "Option::is_none")]
    pub request_schema: Option<String>,
    /// The narrowest token scope that reaches this call: `owner`, `agent` or
    /// `read_only`. A floor, exactly as on a resolution — see
    /// [`ResolutionOptionDto`]. `read_only` is the third value because a report
    /// answer is published in the same shape as a remedy and demands no write
    /// authority: it is the floor `iaam_app::ports` defines as reachable by
    /// every token.
    #[serde(rename = "requiredScope")]
    pub required_scope: String,
}

impl ClosingOperationDto {
    /// Address one operation the catalogue has resolved against the contract.
    ///
    /// The one conversion, so that a caveat's remedy and a report standing's
    /// answer cannot come to spell the same operation differently.
    #[must_use]
    pub fn from_operation(resolved: &ActionOperation) -> Self {
        Self {
            operation_id: resolved.operation_id.clone(),
            method: resolved.method.clone(),
            path: resolved.path.clone(),
            request_schema: resolved.request_schema.clone(),
            required_scope: resolved.required_scope.code().to_owned(),
        }
    }
}

/// The typed subject of a caveat.
///
/// Shaped like `ActionSubjectDto`, and for the reason that field exists: a
/// client that wants the caveats about one account must be able to select them
/// without parsing prose. `account_currency` is its own variant because a cash
/// figure and an opening assertion are both per account **and** currency, and a
/// caveat naming only the account would send the reader to the wrong row.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CaveatSubjectDto {
    /// The answer as a whole: a figure the report declined to compute.
    Report,
    Account {
        id: Uuid,
    },
    AccountCurrency {
        account: Uuid,
        currency: CurrencyDto,
    },
    Instrument {
        id: Uuid,
    },
}

impl ConfidenceDto {
    /// `catalog` is a parameter for the reason `MoneyFlowReportDto::from_domain`
    /// takes its actions as one: the transport resolves an operation through its
    /// catalogue and the DTO cannot, and a register that could be built without
    /// addressing its remedies would eventually be built that way.
    #[must_use]
    pub fn from_domain(confidence: &ReportConfidence, catalog: &ActionCatalog) -> Self {
        Self {
            goal: confidence.goal().code().to_owned(),
            undecomposed_outflows: confidence
                .undecomposed_outflows()
                .iter()
                .map(UndecomposedOutflowShareDto::from_domain)
                .collect(),
            // From the register, never beside it: the domain type has no
            // `complete` field to copy, so the two cannot fall out of step.
            complete: confidence.complete(),
            caveats: confidence
                .caveats()
                .iter()
                .map(|caveat| CaveatDto::from_domain(caveat, catalog))
                .collect(),
        }
    }
}

impl CaveatDto {
    fn from_domain(caveat: &Caveat, catalog: &ActionCatalog) -> Self {
        Self {
            kind: caveat.kind().code().to_owned(),
            subject: CaveatSubjectDto::from_domain(caveat.subject()),
            detail: caveat.detail().to_owned(),
            see: caveat.see().to_owned(),
            // Resolved, not spelled. The core names the operation and the
            // catalogue says where it lives, so the register cannot publish a
            // route the contract does not declare: `ActionCatalog::from_openapi`
            // fails the server's start-up before it could.
            closed_by: caveat
                .closed_by()
                .iter()
                .map(|key| ClosingOperationDto::from_operation(catalog.operation(*key)))
                .collect(),
        }
    }
}

impl CaveatSubjectDto {
    fn from_domain(subject: CaveatSubject) -> Self {
        match subject {
            CaveatSubject::Report => Self::Report,
            CaveatSubject::Account(account) => Self::Account {
                id: account.inner(),
            },
            CaveatSubject::AccountCurrency { account, currency } => Self::AccountCurrency {
                account: account.inner(),
                currency: CurrencyDto::from_domain(currency),
            },
            CaveatSubject::Instrument(instrument) => Self::Instrument {
                id: instrument.inner(),
            },
        }
    }
}

/// The population a report answered about.
///
/// Every report carries one. The quality fields of a report — data quality,
/// uncovered positions, unproven bases — all concern defects **inside** the
/// calculation, and each of them can be clean while the accounts selected for
/// it were the wrong ones: selection happens before the fold, so nothing
/// computed afterwards can see what was left out. This block is the second
/// statement, and without it a report over part of the owner's money reads as
/// an answer about all of it.
///
/// **`covered` and `outside` together are the whole denominator, and it is the
/// accounts this instance has been told about.** An account of the owner's that
/// was never created here appears in neither list, and it is not reported as
/// missing: it is invisible to the fold rather than omitted by it. That bound
/// is why the verdict below is called `known_account_coverage` and not
/// `completeness` — the old name invited a client to read `whole` as "these
/// figures are all of his money", which this API cannot know and does not say.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PopulationDto {
    /// The scope the report was computed over.
    pub contour: Uuid,
    /// Which version of that scope's membership these figures were folded over.
    ///
    /// The first coordinate of the answer, beside `retirement_revision` below,
    /// and it is here for the same reason: a version names a membership, and a
    /// later version can name a different one.
    ///
    /// **Two figures computed against different contour versions are not comparable.**
    /// The distance between them is the boundary moving as much as it is the
    /// money moving, and neither figure says which. Quote the pair with any
    /// figure meant to be set beside another, and where the pair differs say
    /// the perimeter changed, rather than reporting a change in his money.
    pub contour_version: u32,
    /// How much of what the system knows about this report answered about.
    ///
    /// `whole` — every account the system knows of is covered. `bounded` —
    /// accounts are outside, and the owner has ruled on each of them, whether
    /// by placing it in a scope of his own or by ruling it outside every scope.
    /// `undecided` — accounts are outside that nobody has ruled on at all, so
    /// the report answers about a part of the owner's money that nobody has
    /// delimited.
    ///
    /// `undecided` outranks `bounded`: one account nobody has ruled on is
    /// enough, however many deliberate omissions stand beside it. And an
    /// account he ruled outside deliberately is `bounded`, never `whole`: this
    /// field says what the figures cover, not how tidy his decisions are.
    ///
    /// **Read the name before reporting the value.** `whole` says "every
    /// account we know of", never "everything he has". Nothing in this API sees
    /// a source document — the import path receives the rows a client chose to
    /// send it — so an export holding seven accounts of which four were ever
    /// created here produces `whole` over the four, and a client that reports
    /// that as complete coverage is making a claim this API did not make. The
    /// check is not in this field: it is comparing `covered` and `outside`
    /// against the accounts the source actually holds, which only the holder of
    /// the source can do.
    pub known_account_coverage: String,
    /// The accounts inside the report's scope — the population the figures were
    /// folded over. Always present; the same set the report's own rows are
    /// built from.
    pub covered: Vec<PopulationAccountDto>,
    /// The accounts the system knows about that this report did not cover.
    /// Always present: an empty array says the report covered everything known,
    /// while an absent key is indistinguishable from a report that never asked.
    pub outside: Vec<PopulationAccountDto>,
    /// Which state of the owner's retirement declarations these figures were
    /// computed under.
    ///
    /// The second coordinate of the answer, beside `contour_version`, and it is
    /// here for the same reason: a retirement suppresses a row in the asset
    /// snapshot, so two runs of one report over one contour version can differ,
    /// and the pair says whether two answers are comparable. `0` is «he has
    /// retired nothing», which is a real coordinate and where every owner
    /// starts. It advances on every accepted declaration and withdrawal, over
    /// all of his accounts at once — one number for the whole axis, exactly as
    /// one contour version names a whole membership.
    pub retirement_revision: u32,
}

/// One account in a report's population.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PopulationAccountDto {
    pub account: Uuid,
    /// The account's title, so that an owner asked to rule on an omission is
    /// not asked about a bare identifier.
    pub title: String,
    /// The institution he said holds it, when he said. Absent, never null and
    /// never guessed: two accounts he calls one word, at two banks, are one
    /// line apart in `outside` and are not the same question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub institution: Option<String>,
    /// `covered` — inside the report's scope. `outside_by_decision` — outside
    /// it because the owner ruled the account outside every scope and said why.
    /// `outside_placed_elsewhere` — outside it, and he has placed the account
    /// in a scope of his own: he said where it belongs, not that it does not
    /// belong here. `outside_undecided` — outside it and in no scope at all:
    /// **nobody has ruled on whether it belongs**, which is a different
    /// statement from a deliberate omission and must not be read as one.
    pub standing: String,
    /// The date the owner said this product ceased to exist, when he has said.
    ///
    /// **A second axis, not a fifth standing.** A closed term deposit is
    /// normally `covered` *and* retired: it stays inside the contour so that
    /// the interest it paid keeps counting as an earning and the movement that
    /// returned its balance stays internal. Read the two fields separately, and
    /// never report a retirement as an exclusion.
    ///
    /// This is also the explanation for a row that is not in `accounts[]`: from
    /// this date on, the asset snapshot drops a retired account's row where all
    /// of its figures are zero. Where a figure is not zero the row stands, and
    /// `confidence` carries `retired_account_not_empty` for it — a retirement
    /// never hides money.
    ///
    /// Absent is «he has not said». It is never inferred from a balance that
    /// reached zero or from an account that stopped moving.
    #[serde(
        default,
        with = "iso_date::option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<String>, format = Date)]
    pub retirement: Option<Date>,
}

impl PopulationDto {
    #[must_use]
    pub fn from_domain(population: &ReportPopulation) -> Self {
        Self {
            contour: population.contour.0,
            contour_version: population.version.0,
            known_account_coverage: population.known_account_coverage().code().to_owned(),
            covered: population
                .covered()
                .map(PopulationAccountDto::from_domain)
                .collect(),
            outside: population
                .outside()
                .map(PopulationAccountDto::from_domain)
                .collect(),
            retirement_revision: population.retirement_revision.0,
        }
    }
}

impl PopulationAccountDto {
    fn from_domain(entry: &PopulationAccount) -> Self {
        Self {
            account: entry.account.inner(),
            title: entry.title.clone(),
            institution: entry.institution.clone(),
            standing: entry.standing.code().to_owned(),
            retirement: entry.retirement,
        }
    }
}

/// What a figure was folded over beyond the journal, and what it could not
/// include.
///
/// Every report carries one, always, exactly as `population` does. `population`
/// says **which accounts** the figures are about; this says **which rows**. They
/// are two coordinates of one answer and neither substitutes for the other: a
/// report can cover every account the system knows of and still be folded over
/// rows nobody has confirmed.
///
/// The default is the journal alone, and it stays the default. A figure that
/// quietly folded unconfirmed rows would be a figure whose provenance cannot be
/// read off the answer that carries it, which is worse than no figure.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct HeldRowsDto {
    /// The scope the request named, echoed: `none`, `all` or `named`.
    ///
    /// Here because `sessions` alone cannot say it. An empty list under `all`
    /// means the owner is holding nothing; the same empty list under `none`
    /// means nobody asked. A reader that could not tell those apart would read
    /// the first as the second and stop looking — the same reason
    /// `complete_through` is published on an empty market series.
    pub requested: String,
    /// One entry per session the scope resolved to. Empty under `none`.
    pub sessions: Vec<HeldSessionDto>,
    /// How many held rows became no fact at all, over every folded session.
    ///
    /// **A field, not a caveat.** A row with an unanswered question or a
    /// reading that failed produces nothing, so figures «including held rows»
    /// are systematically short exactly where attention is owed. An answer that
    /// did not publish this count would manufacture confident wrong arithmetic.
    /// `0` under `none` is not a claim about any session: nothing was asked
    /// for, so nothing was left out.
    pub retained_unrecorded: usize,
}

/// One session a report was asked to fold, and what it contributed.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct HeldSessionDto {
    pub session: Uuid,
    /// The session's own state — `open`, `committed` or `abandoned` — as
    /// `GET /v1/import-sessions` prints it.
    pub state: String,
    /// What this session put into the figures. Three words, and the reader
    /// never has to reason about an absence:
    ///
    /// - `folded` — the session is open and its planned facts are in the
    ///   figures. The counts below are present and describe that plan;
    /// - `already_in_journal` — the session is committed. Its rows reached the
    ///   journal, so the figures hold them **once**, by the ordinary path;
    ///   folding the plan beside the journal would count that money twice.
    ///   Naming a committed session is not refused: committing between two
    ///   reads must not turn a request that worked into one that fails, and the
    ///   figure is the same either way;
    /// - `abandoned` — the session was abandoned and its rows will never become
    ///   facts. The figures are the journal's alone, which is the answer rather
    ///   than a defect.
    pub contribution: String,
    /// The stamp of the plan these figures were folded from. Present exactly
    /// when `contribution` is `folded`.
    ///
    /// The same stamp the commit call checks, so a reader can fetch the
    /// session's assessment and see whether the plan behind this figure is the
    /// plan he read. Opaque: it is a fingerprint of the plan, and a client that
    /// parsed it would depend on how the plan is rendered rather than on what
    /// it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// How many planned facts were folded into these figures. Present exactly
    /// when `contribution` is `folded`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facts: Option<usize>,
    /// How many planned facts the report's own date left out — a held row dated
    /// after it, outside the answer exactly as a journal row dated after it is.
    /// Present exactly when `contribution` is `folded`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub beyond_the_report_date: Option<usize>,
    /// How many of the session's rows carry an idempotency key the journal
    /// already holds. Not folded — the journal holds them, and folding them
    /// beside it would count them twice. Present exactly when `contribution` is
    /// `folded`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub already_in_journal: Option<usize>,
    /// How many rows became no fact at all: an unanswered question, or a row
    /// the reader could not read. **The figures are short by these.** Present
    /// exactly when `contribution` is `folded`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained_unrecorded: Option<usize>,
    /// How many rows were read, understood, and correctly produce no fact.
    /// The figures are **not** short by these: nothing is owed for a row that
    /// moves nothing. Counted apart from `retained_unrecorded` so a reader is
    /// not sent looking for money that was never there. Present exactly when
    /// `contribution` is `folded`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_without_fact: Option<usize>,
}

impl HeldRowsDto {
    /// Copied from the answer that folded them. The transport counts nothing:
    /// every number here is the planner's own, taken from the plan the events
    /// came from.
    #[must_use]
    pub fn from_domain(held: &HeldRows) -> Self {
        Self {
            requested: held.requested.code().to_owned(),
            sessions: held
                .sessions
                .iter()
                .map(HeldSessionDto::from_domain)
                .collect(),
            retained_unrecorded: held.retained_unrecorded,
        }
    }
}

impl HeldSessionDto {
    fn from_domain(session: &HeldSession) -> Self {
        let folded = match &session.contribution {
            HeldContribution::Folded(folded) => Some(folded),
            HeldContribution::AlreadyInJournal | HeldContribution::Abandoned => None,
        };
        Self {
            session: session.session.inner(),
            state: session.state.code().to_owned(),
            contribution: session.contribution.code().to_owned(),
            revision: folded.map(|folded| folded.revision.0.clone()),
            facts: folded.map(|folded| folded.facts),
            beyond_the_report_date: folded.map(|folded| folded.beyond_the_report_date),
            already_in_journal: folded.map(|folded| folded.already_in_journal),
            retained_unrecorded: folded.map(|folded| folded.retained_unrecorded),
            settled_without_fact: folded.map(|folded| folded.settled_without_fact),
        }
    }
}

/// Cash movement report over an inclusive interval.
///
/// `currencies` carries the rows, one per currency the covered accounts moved
/// cash in. Everything else on this object is a fact about the interval as a
/// whole rather than about any one currency: the contour and its version say
/// whose money and under what membership, `from`/`to` and
/// `category_rule_versions` say when and under which rule history, and
/// `population` and `held_rows` say which accounts and rows the fold covers —
/// none of it varies row to row, and none of it could be reconstructed by
/// reading the currencies alone.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct MoneyFlowReportDto {
    /// What would have to be true for these figures to be a complete account of
    /// the interval's money, and which of those things are not. First, for the
    /// reason it is first on the balances answer.
    pub confidence: ConfidenceDto,
    pub contour: Uuid,
    pub contour_version: u32,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub from: Date,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub to: Date,
    pub category_rule_versions: Vec<u32>,
    /// One row per currency the covered accounts moved cash in over the
    /// interval, with each of this report's quantities stated for that
    /// currency alone — currencies are never converted or summed together.
    pub currencies: Vec<MoneyFlowCurrencyDto>,
    /// Accounts whose own cash change the six quantities do not explain.
    pub unexplained: Vec<AccountResidualDto>,
    /// Account-and-currency cash pairs omitted because a bond trade lacked accrued interest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unprojected_cash: Vec<UnprojectedCashDto>,
    /// What this report leaves outstanding. Always present: an empty array says
    /// the report was examined and found nothing, while an absent key would be
    /// indistinguishable from a bug to the agent reading it.
    pub actions: Vec<ActionDto>,
    /// The accounts this report covered, and the known accounts it did not.
    pub population: PopulationDto,
    /// The held rows these figures were folded over, and what they could not
    /// include. Always present: the empty block says the figures are the
    /// journal and nothing else.
    pub held_rows: HeldRowsDto,
    /// The owner's own word for every category this report references — the
    /// `category` of each row under `went_out_by_category`, and of each
    /// `earned_by_capital_by_source` that names one. Look a category up here
    /// rather than calling `GET /v1/categories`.
    ///
    /// **A retired category is named here, never dropped.** A breakdown
    /// legitimately references a category the owner has since retired, and
    /// `retired` says so; a caller shown only a title would offer him one he
    /// has said he no longer files under.
    ///
    /// A row whose `category` has no entry here names a category this instance
    /// does not hold — the directory keeps every category he has ever made,
    /// retirement included. The row is published unchanged, with the identifier
    /// that is its reference, and no word is invented for it.
    pub categories: Vec<CategoryNameDto>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AccountResidualDto {
    pub account: Uuid,
    pub currency: CurrencyDto,
    pub amount: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct MoneyFlowCurrencyDto {
    pub currency: CurrencyDto,
    pub came_in: String,
    pub went_out: String,
    pub earned_by_capital: String,
    pub moved_into_assets: String,
    pub fees: String,
    pub taxes: String,
    pub internal_transfers: String,
    /// Cash that moved on an account of this contour towards or from an account
    /// of the owner's the source did not name.
    ///
    /// Signed, and it is **inside** the identity that `residual` checks: the
    /// money really did move. What it is not is placed — the far side is
    /// unnamed, and no contour can prove it holds every account the owner has,
    /// so this is neither `came_in`/`went_out` nor `internal_transfers`. It is
    /// never given a spending category, because «what did I spend it on» is not
    /// a question anyone can ask of a movement that may not have been spending.
    pub indeterminate: String,
    /// The magnitude of movements the source stated and gave no direction.
    ///
    /// Positive, and **outside** the identity: no cash moved as far as this
    /// journal is concerned, because such a fact posts nothing. It is here so
    /// that a reader comparing this report with a statement sees the difference
    /// named rather than discovering it as a gap. A non-zero figure means the
    /// account of the interval is short by at least this much, in one direction
    /// or the other.
    pub unstated: String,
    pub cash_delta: String,
    pub residual: String,
    pub went_out_by_category: Vec<CategoryAmountDto>,
    /// What the capital earned, split by what produced it. Sums to
    /// `earned_by_capital`: the same amounts along another axis, never a second
    /// set of figures.
    pub earned_by_capital_by_source: Vec<EarningSourceAmountDto>,
    pub not_decomposed: NotDecomposedDto,
}

/// One source of earnings and what it produced over the interval.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct EarningSourceAmountDto {
    /// Which account produced it. For a deposit or a savings account this is
    /// the asset itself.
    pub account: Uuid,
    /// Which security produced it, where one did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instrument: Option<Uuid>,
    /// Which income category the owner's rules put it in — cashback, interest
    /// on a balance, a coupon. Absent means no rule covers it: an undecomposed
    /// earning is its own line, never folded into a bucket.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<Uuid>,
    /// Which kind of income produced this earning, when stated. Kept apart
    /// even when no security or owner category names the source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub income_kind: Option<IncomeKindDto>,
    pub amount: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CategoryAmountDto {
    pub category: Uuid,
    pub amount: String,
}

/// One exact minor-unit line in an analytical category split request.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CategorySplitAmountInputDto {
    pub category: Uuid,
    pub amount_minor: i64,
}

/// One basis-point share line in an analytical category split request.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CategorySplitShareInputDto {
    pub category: Uuid,
    pub share_bps: u32,
}

/// Request body for defining or replacing an event's analytical category split.
///
/// Provide either `lines` (exact positive minor units summing to 100% of the
/// operation's cash leg) or `shares` (basis points summing to 10,000 bps, with
/// any rounding remainder placed on the largest share line).
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct EventCategorySplitRequestDto {
    #[serde(default)]
    pub lines: Option<Vec<CategorySplitAmountInputDto>>,
    #[serde(default)]
    pub shares: Option<Vec<CategorySplitShareInputDto>>,
}

/// One resolved analytical category split line.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CategorySplitLineDto {
    pub category: Uuid,
    pub amount_minor: i64,
}

/// Response describing an event's analytical category split.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct EventCategorySplitResponseDto {
    pub event: Uuid,
    pub currency: CurrencyDto,
    pub lines: Vec<CategorySplitLineDto>,
}

impl EventCategorySplitResponseDto {
    pub fn from_port(view: iaam_app::ports::EventCategorySplitView) -> Self {
        Self {
            event: view.event.inner(),
            currency: CurrencyDto::from_domain(view.currency),
            lines: view
                .lines
                .into_iter()
                .map(|line| CategorySplitLineDto {
                    category: line.category.inner(),
                    amount_minor: line.amount.raw(),
                })
                .collect(),
        }
    }
}

/// The owner's own word for one category a report references.
///
/// The counterpart of `PopulationAccountDto`, for the other thing a breakdown
/// row names: the row carries the identifier, and this carries what a reader
/// needs in order to say the row out loud.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CategoryNameDto {
    /// The category this names, exactly as the rows above print it.
    pub category: Uuid,
    /// His word for what money filed here was for. His register rather than a
    /// vocabulary of ours, and the string a figure is read out to him under —
    /// never the identifier beside it.
    pub title: String,
    /// Whether he has retired it, so that a caller does not offer it as
    /// somewhere new spending can be filed. Named rather than filtered out:
    /// the rows that reference it are still part of the answer. When he retired
    /// it is published by `GET /v1/categories`, whose identifier this is.
    pub retired: bool,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct NotDecomposedDto {
    pub count: u64,
    pub amount: String,
    pub by_account: Vec<NotDecomposedAccountDto>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct NotDecomposedAccountDto {
    pub account: Uuid,
    pub count: u64,
    pub amount: String,
}

impl MoneyFlowReportDto {
    /// `actions` is a parameter rather than a field set afterwards: the transport
    /// resolves an operation through its catalogue and the DTO cannot, and a
    /// carrier that could be built without them would eventually be.
    pub fn from_domain(
        outcome: &MoneyFlowOutcome,
        actions: Vec<ActionDto>,
        catalog: &ActionCatalog,
    ) -> Result<Self, MoneyFlowError> {
        // The whole outcome rather than its two halves: the register is a
        // statement about the pair, and a signature that took them separately
        // would let a caller summarise one flow beside another's population.
        let confidence = ConfidenceDto::from_domain(&outcome.confidence()?, catalog);
        let report = &outcome.report;
        let population = &outcome.population;
        let currencies = report
            .flow
            .currencies()
            .map(|currency| {
                let went_out_by_category = report
                    .flow
                    .went_out_by_category(currency)?
                    .into_iter()
                    .map(|(category, amount)| CategoryAmountDto {
                        category: category.inner(),
                        amount: amount.to_calc_dec().inner().to_string(),
                    })
                    .collect();
                let earned_by_capital_by_source = report
                    .flow
                    .earned_by_capital_by_source(currency)?
                    .into_iter()
                    .map(|(source, amount)| EarningSourceAmountDto {
                        account: source.account.inner(),
                        instrument: source.instrument.map(|id| id.inner()),
                        category: source.category.map(|category| category.inner()),
                        income_kind: source.income_kind.map(IncomeKindDto::from_domain),
                        amount: amount.to_calc_dec().inner().to_string(),
                    })
                    .collect();
                let (count, amount) = report.flow.not_decomposed(currency)?;
                let by_account = report
                    .flow
                    .not_decomposed_by_account(currency)?
                    .into_iter()
                    .map(|(account, count, amount)| NotDecomposedAccountDto {
                        account: account.inner(),
                        count,
                        amount: amount.to_calc_dec().inner().to_string(),
                    })
                    .collect();
                Ok(MoneyFlowCurrencyDto {
                    currency: CurrencyDto::from_domain(currency),
                    came_in: report
                        .flow
                        .came_in(currency)?
                        .to_calc_dec()
                        .inner()
                        .to_string(),
                    went_out: report
                        .flow
                        .went_out(currency)?
                        .to_calc_dec()
                        .inner()
                        .to_string(),
                    earned_by_capital: report
                        .flow
                        .earned_by_capital(currency)?
                        .to_calc_dec()
                        .inner()
                        .to_string(),
                    moved_into_assets: report
                        .flow
                        .moved_into_assets(currency)?
                        .to_calc_dec()
                        .inner()
                        .to_string(),
                    fees: report
                        .flow
                        .fees(currency)?
                        .to_calc_dec()
                        .inner()
                        .to_string(),
                    taxes: report
                        .flow
                        .taxes(currency)?
                        .to_calc_dec()
                        .inner()
                        .to_string(),
                    internal_transfers: report
                        .flow
                        .internal_transfers(currency)?
                        .to_calc_dec()
                        .inner()
                        .to_string(),
                    indeterminate: report
                        .flow
                        .indeterminate(currency)?
                        .to_calc_dec()
                        .inner()
                        .to_string(),
                    unstated: report
                        .flow
                        .unstated(currency)?
                        .to_calc_dec()
                        .inner()
                        .to_string(),
                    cash_delta: report
                        .flow
                        .cash_delta(currency)?
                        .to_calc_dec()
                        .inner()
                        .to_string(),
                    residual: report
                        .flow
                        .residual(currency)?
                        .to_calc_dec()
                        .inner()
                        .to_string(),
                    went_out_by_category,
                    earned_by_capital_by_source,
                    not_decomposed: NotDecomposedDto {
                        count,
                        amount: amount.to_calc_dec().inner().to_string(),
                        by_account,
                    },
                })
            })
            .collect::<Result<Vec<_>, MoneyFlowError>>()?;
        let unexplained = report
            .flow
            .residuals_by_account()?
            .into_iter()
            .map(|(account, money)| AccountResidualDto {
                account: account.inner(),
                currency: CurrencyDto::from_domain(money.currency()),
                amount: money.to_calc_dec().inner().to_string(),
            })
            .collect();
        Ok(Self {
            confidence,
            contour: report.contour.0,
            contour_version: report.version.0,
            from: report.from,
            to: report.to,
            category_rule_versions: report.category_rule_versions.clone(),
            currencies,
            unexplained,
            unprojected_cash: report
                .flow
                .unprojected_cash()
                .map(UnprojectedCashDto::from_domain)
                .collect(),
            actions,
            population: PopulationDto::from_domain(population),
            held_rows: HeldRowsDto::from_domain(&outcome.held_rows),
            categories: outcome
                .categories
                .iter()
                .map(|category| CategoryNameDto {
                    category: category.category.inner(),
                    title: category.title.clone(),
                    retired: category.retired,
                })
                .collect(),
        })
    }
}

/// Gross, withdrawn and derived net contribution figures, per currency.
///
/// Currencies are never converted or summed together: one row per currency
/// that appears in either column. Net is derived by the core, never stored.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ContributionCurrencyFiguresDto {
    pub currency: CurrencyDto,
    pub gross: String,
    pub withdrawn: String,
    pub net: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ContributionFiguresDto {
    pub currencies: Vec<ContributionCurrencyFiguresDto>,
}

impl ContributionFiguresDto {
    fn from_domain(figures: &ContributionFigures) -> Result<Self, MoneyError> {
        let currencies = figures
            .currency_figures()?
            .into_iter()
            .map(|row| ContributionCurrencyFiguresDto {
                currency: CurrencyDto::from_domain(row.currency),
                gross: row.gross.to_calc_dec().inner().to_string(),
                withdrawn: row.withdrawn.to_calc_dec().inner().to_string(),
                net: row.net.to_calc_dec().inner().to_string(),
            })
            .collect();
        Ok(Self { currencies })
    }
}

/// One broker's figures for one month or for the whole period.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ContributionBrokerFiguresDto {
    pub broker: String,
    pub figures: ContributionFiguresDto,
}

/// One month of the report, with figures per broker as well as in total.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ContributionMonthDto {
    /// `YYYY-MM`.
    pub month: String,
    /// Whether the month was not complete when the report was folded: the
    /// period starts after its first day, ends before its last day, or `as_of`
    /// is earlier than its last day.
    pub partial: bool,
    pub totals: ContributionFiguresDto,
    /// One row per broker known to the report, in broker code order, with
    /// zero figures for a broker that moved nothing this month.
    pub brokers: Vec<ContributionBrokerFiguresDto>,
}

/// An event counted in the figures.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ContributionIncludedDto {
    pub event: Uuid,
    pub account: Uuid,
    /// Identity of the source this event arrived from.
    pub source: Uuid,
    /// The reader that produced this event, exactly the `reader` value from
    /// the journal.
    pub reader: String,
    pub broker: String,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub date: Date,
    pub kind: String,
    /// `contributed` or `withdrawn`.
    pub flow: String,
    pub amount: AmountDto,
    /// `broker` when the counted record is the broker's own cash record, or
    /// `bank` when only the bank side of the transfer exists.
    pub evidence: String,
}

/// An event deliberately left out of the figures, with its reason.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ContributionExcludedDto {
    pub event: Uuid,
    pub account: Uuid,
    /// Identity of the source this event arrived from.
    pub source: Uuid,
    /// The reader that produced this event, exactly the `reader` value from
    /// the journal.
    pub reader: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broker: Option<String>,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub date: Date,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<AmountDto>,
    /// Machine-readable reason the event is not in the figures.
    pub reason: String,
    /// What that reason means, in one sentence.
    pub reason_detail: String,
    /// The other side of the transfer, when one is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paired_with: Option<Uuid>,
}

/// An event on a covered broker account that could not be placed in either
/// column, with its reason.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ContributionUnresolvedDto {
    pub event: Uuid,
    pub account: Uuid,
    /// Identity of the source this event arrived from.
    pub source: Uuid,
    /// The reader that produced this event, exactly the `reader` value from
    /// the journal.
    pub reader: String,
    pub broker: String,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub date: Date,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<AmountDto>,
    /// Machine-readable reason the movement could not be counted.
    pub reason: String,
    /// What that reason means, in one sentence.
    pub reason_detail: String,
    /// The suspected counterpart's event, when two broker legs may be one
    /// unconfirmed transfer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paired_with: Option<Uuid>,
}

/// The contribution report: gross, withdrawn and net per month and per broker
/// for the period, with year totals, every included and excluded event behind
/// the figures, and unresolved movements that need attention.
///
/// `definition` is the one published definition every figure follows; a client
/// never rebuilds the arithmetic, eliminates duplicates or decides which side
/// of a transfer counts.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ContributionsReportDto {
    /// What would have to be true for these figures to be complete, and which
    /// of those things are not. First, for the reason it is first on every
    /// report that carries it.
    pub confidence: ConfidenceDto,
    pub contour: Uuid,
    pub contour_version: u32,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub from: Date,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub to: Date,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub as_of: Date,
    /// The published definition of what counts as a contribution and what does
    /// not.
    pub definition: String,
    /// One row per month in the period, in chronological order.
    pub months: Vec<ContributionMonthDto>,
    /// One row per broker known to the report, with the period's totals.
    pub brokers: Vec<ContributionBrokerFiguresDto>,
    /// The period's totals across brokers.
    pub totals: ContributionFiguresDto,
    /// Every event counted in the figures, with the side it came from.
    pub included: Vec<ContributionIncludedDto>,
    /// Every movement on the covered accounts left out, with its reason.
    pub excluded: Vec<ContributionExcludedDto>,
    /// Every movement that could not be counted, with its reason.
    pub unresolved: Vec<ContributionUnresolvedDto>,
    pub population: PopulationDto,
    pub held_rows: HeldRowsDto,
}

impl ContributionsReportDto {
    /// Build the published answer from the folded report and its population.
    pub fn from_domain(
        outcome: &ContributionsOutcome,
        catalog: &ActionCatalog,
    ) -> Result<Self, MoneyError> {
        let confidence = ConfidenceDto::from_domain(&outcome.confidence(), catalog);
        let report = &outcome.report;
        let months = report
            .months
            .iter()
            .map(|month| {
                let brokers = month
                    .brokers
                    .iter()
                    .map(|row| {
                        Ok(ContributionBrokerFiguresDto {
                            broker: row.broker.clone(),
                            figures: ContributionFiguresDto::from_domain(&row.figures)?,
                        })
                    })
                    .collect::<Result<Vec<_>, MoneyError>>()?;
                Ok(ContributionMonthDto {
                    month: month.month.clone(),
                    partial: month.partial,
                    totals: ContributionFiguresDto::from_domain(&month.totals)?,
                    brokers,
                })
            })
            .collect::<Result<Vec<_>, MoneyError>>()?;
        let brokers = report
            .brokers
            .iter()
            .map(|row| {
                Ok(ContributionBrokerFiguresDto {
                    broker: row.broker.clone(),
                    figures: ContributionFiguresDto::from_domain(&row.figures)?,
                })
            })
            .collect::<Result<Vec<_>, MoneyError>>()?;
        let included = report
            .included
            .iter()
            .map(|row| ContributionIncludedDto {
                event: row.event.inner(),
                account: row.account.inner(),
                source: row.source.inner(),
                reader: row.reader.clone(),
                broker: row.broker.clone(),
                date: row.date,
                kind: row.kind.to_owned(),
                flow: row.flow.code().to_owned(),
                amount: AmountDto::from_money(row.amount),
                evidence: row.evidence.code().to_owned(),
            })
            .collect();
        let excluded = report
            .excluded
            .iter()
            .map(|row| ContributionExcludedDto {
                event: row.event.inner(),
                account: row.account.inner(),
                source: row.source.inner(),
                reader: row.reader.clone(),
                broker: row.broker.clone(),
                date: row.date,
                kind: row.kind.to_owned(),
                amount: row.amount.map(AmountDto::from_money),
                reason: row.reason.code().to_owned(),
                reason_detail: row.reason.detail().to_owned(),
                paired_with: row.paired_with.map(|id| id.inner()),
            })
            .collect();
        let unresolved = report
            .unresolved
            .iter()
            .map(|row| ContributionUnresolvedDto {
                event: row.event.inner(),
                account: row.account.inner(),
                source: row.source.inner(),
                reader: row.reader.clone(),
                broker: row.broker.clone(),
                date: row.date,
                kind: row.kind.to_owned(),
                amount: row.amount.map(AmountDto::from_money),
                reason: row.reason.code().to_owned(),
                reason_detail: row.reason.detail().to_owned(),
                paired_with: row.paired_with.map(|id| id.inner()),
            })
            .collect();
        Ok(Self {
            confidence,
            contour: outcome.contour.0,
            contour_version: outcome.contour_version.0,
            from: report.period.from,
            to: report.period.to,
            as_of: report.period.as_of,
            definition: CONTRIBUTION_DEFINITION.to_owned(),
            months,
            brokers,
            totals: ContributionFiguresDto::from_domain(&report.totals)?,
            included,
            excluded,
            unresolved,
            population: PopulationDto::from_domain(&outcome.population),
            held_rows: HeldRowsDto::from_domain(&outcome.held_rows),
        })
    }
}

/// The balances answer: a row per contour account, in `accounts`, and the
/// negative cash the answer as a whole carries.
///
/// An object rather than a bare array of rows, for the reason the market series
/// wrappers are objects: `negative_cash` is one fact about the whole answer, and
/// a copy of it on every row would invite a client to believe it could differ
/// between them. `confidence`, `population` and `held_rows` are the same kind
/// of fact — what would have to hold for these rows to be complete, which
/// accounts they cover, and what they were folded over — and none of the three
/// can be read off any one account's row either.
///
/// For the same fold regrouped with totals, read `/v1/reports/assets`: its
/// `accounts` are these rows grouped by the owner's declared cash class, and
/// its `cash.totals` states each figure kind separately.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct BalancesReportDto {
    /// What would have to be true for these figures to be a complete statement
    /// of what the owner holds, and which of those things are not.
    ///
    /// **First**, before the rows. It was the reader who stopped at the numbers
    /// that this answer failed: a cash figure over an unasserted opening is
    /// movement from an unknown start and not a balance, and `population` stood
    /// last, after `accounts` and `negative_cash`. Both facts were published
    /// and neither was reached. `accounts[].cash[]` no longer lets the number
    /// be reached without the distinction; this block still says which rows are
    /// affected, in one place, without reading every row.
    pub confidence: ConfidenceDto,
    /// One row per contour account: its cash and positions as the journal
    /// states them.
    pub accounts: Vec<AccountBalanceDto>,
    /// Every account-and-currency in the scope whose cash balance is negative.
    /// Always present; empty when none is.
    ///
    /// A **warning, not a prohibition**: a technical overdraft happens on an
    /// ordinary account, and a margin balance is a liability that belongs in
    /// NAV. Nothing refuses, suppresses, or drops a row over it — the answer
    /// states it and the reader judges. A negative figure on an account that
    /// cannot be overdrawn is most often not a balance at all:
    /// `accounts[].cash[].kind` says `movement_since_unknown_start` for it, and
    /// that is the first thing to read.
    pub negative_cash: Vec<NegativeCashDto>,
    /// Account-and-currency cash pairs omitted because a bond trade lacked accrued interest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unprojected_cash: Vec<UnprojectedCashDto>,
    /// The accounts this report covered, and the known accounts it did not.
    ///
    /// On the answer, beside `negative_cash`, for the same reason: it is a fact
    /// about the set. No row can carry it — there is no row for an account the
    /// report left out, and that silence is what this block breaks.
    pub population: PopulationDto,
    /// The held rows these figures were folded over, and what they could not
    /// include. Always present: the empty block says the figures are the
    /// journal and nothing else.
    pub held_rows: HeldRowsDto,
}
/// A balances report for each requested date, in request order.
///
/// `reports` carries the rows: each `report` is the complete body returned by
/// `/v1/reports/balances` for that `as_of`; the date sits beside it so a
/// caller can identify the entry without inspecting account rows. There is
/// nothing true of the series as a whole beyond the dates requested, so the
/// object holds nothing beside this one field.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct BalancesReportSeriesDto {
    /// One complete balances report per requested date, in the order the
    /// dates were requested in.
    pub reports: Vec<BalancesReportSeriesEntryDto>,
}

/// One complete balances report and the date it answers.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct BalancesReportSeriesEntryDto {
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub as_of: Date,
    pub report: BalancesReportDto,
}

/// One account-and-currency carrying a negative cash balance at the report
/// date, and the §11 span it is the tail of.
///
/// Keyed the way a perimeter negative-cash span is keyed, and the assessment is
/// now the source of the dates and the classification: the entry is one fact
/// stated once, not two notions of negative cash to be reconciled with each
/// other.
///
/// The classification is **not** a verdict on the number. Only
/// `unsupported_margin_liability` and `unclassified_negative_cash` refuse the
/// account's period reports, and even then the figure above is stated and the
/// rest of the scope is calculated as usual — read `accounts[].period_reports`
/// for that.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct NegativeCashDto {
    pub account: Uuid,
    pub currency: CurrencyDto,
    pub amount: String,
    /// The date the balance first went negative in this currency and stayed so.
    ///
    /// Null only if the assessment produced no open span for this account and
    /// currency, which the fold that produces both makes unreachable. It is
    /// null rather than the entry being absent because a figure is never
    /// withheld for want of an explanation.
    #[serde(with = "iso_date::option")]
    #[schema(value_type = Option<String>, format = Date)]
    pub from: Option<Date>,
    /// The date the balance returned to non-negative — always null here, and
    /// that is the point: an entry exists because the balance is still negative
    /// at the report date, so its span is still open. A closed span can appear
    /// in `accounts[].period_reports_refused`, and there this field is dated.
    #[serde(with = "iso_date::option")]
    #[schema(value_type = Option<String>, format = Date)]
    pub resolved: Option<Date>,
    /// Why the balance is negative (§11). Null under the same unreachable
    /// condition as `from`.
    pub classification: Option<NegativeCashClassificationDto>,
    /// What the owner said a negative balance on this account would mean. Null
    /// where he has not said, which is most accounts.
    ///
    /// It is layered over `classification` rather than competing with it: the
    /// classification is evidence about *why* this balance is negative, derived
    /// from settlement terms and credit indicators and needing no owner input
    /// (`iaam-sbht`); this is his prior about whether it should be negative at
    /// all.
    pub expectation: Option<NegativeBalanceExpectationDto>,
    /// Whether this figure contradicts what the owner expected — true only
    /// where he said a negative balance here would be unexpected.
    ///
    /// **A warning about a probable error, not a verdict and not a refusal.** A
    /// technical overdraft on a debit card is real and ordinary, which is why
    /// the owner records an expectation rather than a prohibition. Nothing is
    /// refused, suppressed or recalculated when this is true: the figure above
    /// stands, the report stays complete, and the reader is told where to look
    /// first — usually at `accounts[].cash[].kind`, since the reported case
    /// behind this was a missing opening assertion rather than an overdraft.
    ///
    /// Derived from `expectation`, never stored beside it: silence is not a
    /// contradiction, and `ordinary` is the opposite of one.
    pub contradicts_expectation: bool,
}

/// Cash and positions for one contour account.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AccountBalanceDto {
    pub account: Uuid,
    pub cash: Vec<CashFigureDto>,
    pub reconciliation: Vec<ReconciliationStatusDto>,
    pub positions: Vec<PositionQuantityDto>,
    /// The owner's latest stated securities value at or before the report
    /// date, if he has asserted one (`iaam-k3gh.11`). The raw fact, stated
    /// regardless of whether `positions` is already non-empty — read
    /// `/v1/reports/assets`'s `positions.stated` for whether a full
    /// synchronisation has already superseded it.
    pub stated_securities_value: Option<StatedSecuritiesValueDto>,
    /// `calculated` — nothing in §11 stops the period's tax and financial
    /// reports for this account. `refused` — §11 stops them, and
    /// `period_reports_refused` says why.
    ///
    /// The refusal is **this account's alone**: every other row in `accounts`
    /// is calculated exactly as it would have been, which is what §11 requires.
    /// It is also not a refusal of this row: `cash` and `positions` above are
    /// observed facts and are stated either way, because the perimeter always
    /// retains an observable cash effect and declines only to reconstruct
    /// financing economics it does not support.
    pub period_reports: String,
    /// The spans that refuse this account's period reports. Always present;
    /// empty exactly when `period_reports` is `calculated`.
    ///
    /// A span already closed at the report date can appear here: a deficit that
    /// nothing explained still refuses the period it fell in, even though the
    /// balance has since recovered and no `negative_cash` entry remains.
    pub period_reports_refused: Vec<PerimeterRefusalDto>,
}

/// One §11 negative-cash span, as the reason an account's period reports are
/// refused.
///
/// No account field: it is a property of the row it hangs on, and repeating it
/// would invite a client to believe it could differ.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PerimeterRefusalDto {
    pub currency: CurrencyDto,
    /// The date the balance went negative.
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub from: Date,
    /// The date it returned to non-negative; null while it is still open.
    #[serde(with = "iso_date::option")]
    #[schema(value_type = Option<String>, format = Date)]
    pub resolved: Option<Date>,
    pub classification: NegativeCashClassificationDto,
}

/// A cash figure, in a shape that cannot be read without deciding what kind of
/// figure it is.
///
/// This was `{currency, amount, opening}`, and the flag said correctly that an
/// `unasserted` amount is a running sum from an unknown start and not a
/// balance. It was not enough: `amount` could be read without reading
/// `opening`, and it was — an agent ran a first import, took
/// `accounts[].cash[].amount` for holdings, and reported an impossible negative
/// asset. A caveat beside a number loses to the number.
///
/// So there is no field called `amount` any more. The figure is spelled
/// `balance` exactly where it is one, `movement` where it is not, and the
/// variant has to be settled before either can be reached. This is the answer
/// `HoldingPriceDto` already gives for a price, in the same shape and for the
/// same reason: one reader serves both.
///
/// **The `mixed` case is only ever a total.** One account and currency is
/// covered by an opening assertion or is not, so its figure is `balance` or
/// `movement`. A total folded across accounts can be a mixture of the two, and
/// then it carries both parts and no sum of them — see `CashClassTotalDto`.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CashFigureDto {
    /// Every figure folded in rests on an opening assertion covering the state
    /// before the first cash movement in this currency. `balance` is a balance.
    Balance {
        currency: CurrencyDto,
        /// Decimal number as a string: binary floating-point loses pennies.
        #[schema(example = "1000.00")]
        balance: String,
    },
    /// Nothing asserts the state this accumulated from, so `movement` is what
    /// the recorded interval moved and says nothing about what was there
    /// before it. It can be negative on an account that cannot be overdrawn
    /// without anything being wrong: money that arrived before the journal
    /// began and was spent after it makes exactly that figure.
    MovementSinceUnknownStart {
        currency: CurrencyDto,
        #[schema(example = "-500.00")]
        movement: String,
    },
    /// Part of what was folded in is a balance and part is movement. Both parts
    /// are stated and **their sum is not**: it would be neither of them.
    Mixed {
        currency: CurrencyDto,
        /// The part covered by opening assertions.
        #[schema(example = "1000.00")]
        balance: String,
        /// The part accumulated from an unknown start.
        #[schema(example = "-500.00")]
        movement: String,
    },
}

impl CashFigureDto {
    fn from_domain(figure: CashFigure) -> Self {
        let currency = CurrencyDto::from_domain(figure.currency());
        match figure {
            CashFigure::Balance(money) => Self::Balance {
                currency,
                balance: decimal_amount(money),
            },
            CashFigure::Movement(money) => Self::MovementSinceUnknownStart {
                currency,
                movement: decimal_amount(money),
            },
            CashFigure::Mixed { balance, movement } => Self::Mixed {
                currency,
                balance: decimal_amount(balance),
                movement: decimal_amount(movement),
            },
        }
    }
}

/// A posted amount as the decimal string every cash figure in this module is
/// spelled with.
fn decimal_amount(money: Money) -> String {
    money.to_calc_dec().inner().to_string()
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PositionQuantityDto {
    pub instrument: Uuid,
    pub quantity: String,
}

impl BalancesReportDto {
    /// The held-rows statement is a parameter rather than a field on
    /// `BalancesReport`: that type is the core's, and the core knows nothing
    /// about import sessions. Taking it here means the answer cannot be built
    /// without saying which rows it was folded over.
    pub fn from_domain(
        report: &BalancesReport,
        held_rows: &HeldRows,
        catalog: &ActionCatalog,
    ) -> Self {
        Self {
            // Asked of the report itself. The transport neither folds the rows
            // nor decides what a caveat is: a register assembled here could
            // disagree with the answer printed beside it.
            confidence: ConfidenceDto::from_domain(&report.confidence(), catalog),
            accounts: report
                .accounts
                .iter()
                .map(AccountBalanceDto::from_domain)
                .collect(),
            negative_cash: report
                .negative_cash
                .iter()
                .map(|entry| NegativeCashDto {
                    account: entry.account.inner(),
                    currency: CurrencyDto::from_domain(entry.money.currency()),
                    amount: entry.money.to_calc_dec().inner().to_string(),
                    from: entry.span.map(|span| span.from),
                    resolved: entry.span.and_then(|span| span.resolved),
                    classification: entry.span.map(|span| {
                        NegativeCashClassificationDto::from_domain(&span.classification)
                    }),
                    expectation: entry
                        .expectation
                        .map(NegativeBalanceExpectationDto::from_domain),
                    // Asked of the entry, not recomputed here: the transport
                    // does not decide what contradicts what.
                    contradicts_expectation: entry.contradicts_expectation(),
                })
                .collect(),
            population: PopulationDto::from_domain(&report.population),
            held_rows: HeldRowsDto::from_domain(held_rows),
            unprojected_cash: report
                .unprojected_cash
                .iter()
                .map(UnprojectedCashDto::from_domain)
                .collect(),
        }
    }
}

impl AccountBalanceDto {
    pub fn from_domain(row: &AccountBalanceRow) -> Self {
        Self {
            account: row.account.inner(),
            cash: row
                .cash
                .iter()
                .map(|cash| CashFigureDto::from_domain(CashFigure::for_account(*cash)))
                .collect(),
            reconciliation: row
                .reconciliation
                .iter()
                .map(ReconciliationStatusDto::from_domain)
                .collect(),
            positions: row
                .positions
                .iter()
                .map(|(key, quantity)| PositionQuantityDto {
                    instrument: key.instrument.inner(),
                    quantity: quantity.0.inner().to_string(),
                })
                .collect(),
            stated_securities_value: row
                .stated_securities
                .map(StatedSecuritiesValueDto::from_domain),
            period_reports: row.period_reports.code().to_owned(),
            period_reports_refused: row
                .period_reports
                .refusals()
                .iter()
                .map(|span| PerimeterRefusalDto {
                    currency: CurrencyDto::from_domain(span.currency),
                    from: span.from,
                    resolved: span.resolved,
                    classification: NegativeCashClassificationDto::from_domain(
                        &span.classification,
                    ),
                })
                .collect(),
        }
    }
}

/// What the owner holds at a date, grouped by the class of cash he declared.
///
/// The report the balances answer is not: `/v1/reports/balances` states a
/// figure per account and currency, with no total and no grouping, so the
/// owner's own question — how much is on deposit, how much on savings, how
/// much is invested, what the whole is worth — could only be assembled by
/// grouping accounts on their titles.
///
/// **The fields are in the order they must be read.** The register first, for
/// the reason it is first on the balances answer. Then the two halves: `cash`
/// is exact, and `positions` is worth what a quote said on the date it names.
/// Only then `total`, which mixes them. A reader who met the total first could
/// not tell which part of it a market can move overnight.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AssetSnapshotDto {
    /// What would have to be true for these figures to be a complete statement
    /// of what the owner holds, and which of those things are not.
    pub confidence: ConfidenceDto,
    /// The date the snapshot is taken at.
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub as_of: Date,
    /// The exact half.
    pub cash: CashSideDto,
    /// The market-dependent half.
    pub positions: PositionsSideDto,
    /// Both halves added, per currency. Nothing is converted, so a currency
    /// present in only one half appears here as that half alone.
    ///
    /// A calculated value rather than a posted amount: the moment a quote
    /// enters a figure the figure stops being a bank balance, and the type says
    /// so.
    ///
    /// **A currency whose cash is not entirely balances is absent from this
    /// list, halves and all.** It is the one figure here that cannot say what
    /// it is — a whole is a single number by definition — and it is the figure
    /// a reader in a hurry stops at. While part of a currency's cash is
    /// movement from an unknown start there is no whole to state, so none is
    /// stated, exactly as an unvalued holding is absent from the position total
    /// rather than valued at zero. Nothing is withheld but the addition:
    /// `cash.totals` and `positions.totals` state both halves for every
    /// currency, and `confidence` names the accounts that would anchor them.
    pub total: Vec<CalcMoneyDto>,
    /// Account-and-currency cash pairs omitted because a bond trade lacked accrued interest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unprojected_cash: Vec<UnprojectedCashDto>,
    /// The rows every total above was folded from — the balances answer's own
    /// rows. They are here so a total can be checked against them inside one
    /// response rather than against a second request that may have read a
    /// different journal.
    pub accounts: Vec<AssetAccountDto>,
    /// The accounts this answer covered, and the known accounts it did not. A
    /// total that silently omits an account is worse than no total.
    pub population: PopulationDto,
    /// The held rows these figures were folded over, and what they could not
    /// include. Always present: the empty block says the figures are the
    /// journal and nothing else.
    pub held_rows: HeldRowsDto,
}

/// An asset snapshot for each requested date, in request order.
///
/// `reports` carries the rows: each `report` is the complete body returned by
/// `/v1/reports/assets` for that `as_of`; the date is repeated beside it to
/// give every entry one uniform series envelope. As with the balances series,
/// there is nothing true of the whole series that is not already true of one
/// entry, so the object holds nothing beside this one field.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AssetSnapshotSeriesDto {
    /// One complete asset snapshot per requested date, in the order the dates
    /// were requested in.
    pub reports: Vec<AssetSnapshotSeriesEntryDto>,
}

/// One complete asset snapshot and the date it answers.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AssetSnapshotSeriesEntryDto {
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub as_of: Date,
    pub report: AssetSnapshotDto,
}

/// Cash, as the journal recorded it, grouped by the class the owner declared.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CashSideDto {
    /// One entry per class present among the covered accounts, with the
    /// unstated class first. Always present; empty when the scope holds no
    /// account at all.
    pub classes: Vec<CashClassTotalDto>,
    /// Every class added up, per currency, each entry saying what kind of
    /// figure it is on the same terms a class total does.
    pub totals: Vec<CashFigureDto>,
}

/// One class of cash and what the accounts declared to be it hold.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CashClassTotalDto {
    /// The class the owner declared, in the vocabulary `AccountDto.cash_class`
    /// uses — `deposit`, `savings`, `card_account`, `wallet`. **Null is a
    /// group, not a missing field**: it holds the accounts whose class the
    /// owner has not stated, and nothing guesses one for them.
    pub cash_class: Option<String>,
    /// The accounts folded into these figures, so a heading can be traced to
    /// the rows beneath it.
    pub accounts: Vec<Uuid>,
    /// One figure per currency. Nothing is converted.
    ///
    /// **A class no longer carries one `opening` word for all its currencies.**
    /// An opening assertion is per account *and* currency, so a class can be
    /// anchored in one currency and not in another, and the single flag said
    /// `unasserted` for both. Each figure now says it for itself.
    ///
    /// **When the accounts in a class disagree**, the figure is `mixed`: it
    /// carries the balance part and the movement part and no sum of them. That
    /// is the decision this shape records. The alternatives were worse. Calling
    /// the whole thing movement understates a real balance and makes the
    /// anchored accounts useless at the class level. Publishing one number
    /// under a `mixed` label is worse still — a stock added to a flow denotes
    /// nothing, and a labelled number is still a number a reader can lift out.
    /// Two labelled parts are each a sum of like figures, and a reader who
    /// wants one number must add them himself, which is the moment he decides
    /// the addition means something.
    ///
    /// Which accounts lack the anchor is not repeated here: `confidence`
    /// carries one `running_cash_sum` caveat per account and currency, and a
    /// second copy on this row could fall out of step with it.
    pub totals: Vec<CashFigureDto>,
}

/// Positions, at the prices the journal holds — and, for an account with no
/// position fact yet, a figure the owner stated instead.
///
/// The prices are the ones the journal itself records, the same board the
/// projection builds from `valuation` events. This report runs no market
/// selection of its own: an instrument the journal never priced is reported as
/// unvalued rather than valued from a source this report chose.
///
/// `holdings`/`totals` and `stated`/`stated_totals` are kept apart for the
/// same reason `AssetSnapshotDto.cash` and `.positions` are: they are not the
/// same kind of fact. One is what a quote said; the other is what the owner
/// asserted with no composition (`iaam-k3gh.11`). Mixing them into one figure
/// would make an assertion read as a valuation.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PositionsSideDto {
    /// One entry per instrument held across the scope. Always present.
    pub holdings: Vec<HoldingValueDto>,
    /// Instruments excluded from the aggregate because account units cannot be compared.
    pub incomparable_instruments: Vec<Uuid>,
    /// Position pairs whose quantities could not be reconstructed through a split.
    pub split_refusals: Vec<UnprojectedPositionDto>,
    /// Accounts in this report's scope with no declared cash class and no
    /// position fact in the journal. This names the securities-capable accounts
    /// whose empty holdings could mean securities were never imported; cash-only
    /// classes are not candidates.
    ///
    /// **Not narrowed by `stated`.** An account carrying a stated securities
    /// value is still an account whose composition the journal does not know,
    /// so it stays in this list: the assertion answers what the total should
    /// be, never what the account holds (`iaam-k3gh.11`).
    pub accounts_without_position_facts: Vec<Uuid>,
    /// Accounts whose securities value here is the owner's own assertion
    /// rather than a sum of priced holdings (`iaam-k3gh.11`). See
    /// `OperationKindDto::StatedSecuritiesValue` for the fact and
    /// `stated_totals` for what an entry here adds to.
    ///
    /// **Present only while the assertion is still active.** An account
    /// already carrying a real position — `accounts[].positions` non-empty —
    /// is not listed here even where it once asserted a figure: that is the
    /// whole of how a full synchronisation supersedes the assertion, and
    /// `confidence` carries `securities_value_asserted` for exactly the
    /// accounts that are.
    pub stated: Vec<StatedSecuritiesDto>,
    /// The earliest date any price behind `totals` was for — the oldest link,
    /// and the honest summary of «as of when». Null when nothing was priced.
    ///
    /// The per-holding dates are on `holdings[].price.as_of`: one summary date
    /// cannot say that one instrument is a day stale and another a year.
    #[serde(with = "iso_date::option")]
    #[schema(value_type = Option<String>, format = Date)]
    pub oldest_price_date: Option<Date>,
    /// The priced holdings added up, per currency of the quote. An unvalued
    /// holding is in no total.
    pub totals: Vec<CalcMoneyDto>,
    /// `stated` added up, per currency the owner stated a figure in.
    ///
    /// **Never folded into `totals`.** That list is a sum of quotes; this one
    /// is a sum of assertions, and mixing them would make an owner-stated
    /// number read as a system valuation. Both still reach the snapshot's
    /// `total`, which is how the account's total comes out right without a
    /// composition.
    pub stated_totals: Vec<AmountDto>,
}

/// One account's securities value stated by the owner as a single figure,
/// with no instrument named (`iaam-k3gh.11`). Not a position: it carries no
/// instrument, no quantity and no lot.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct StatedSecuritiesDto {
    pub account: Uuid,
    /// Decimal number as a string: binary floating-point loses pennies.
    pub amount: String,
    pub currency: CurrencyDto,
    /// The date the owner's figure is stated as of — not necessarily the
    /// report date, which may be later.
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub as_of: Date,
}

/// The owner's latest stated securities value for one account, echoed as the
/// journal holds it regardless of whether it still counts toward anything.
/// `PositionsSideDto.stated` is where a client checks whether it does.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct StatedSecuritiesValueDto {
    /// Decimal number as a string: binary floating-point loses pennies.
    pub amount: String,
    pub currency: CurrencyDto,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub as_of: Date,
}

impl StatedSecuritiesValueDto {
    fn from_domain(value: iaam_core::projection::stated_securities::StatedSecuritiesValue) -> Self {
        Self {
            amount: decimal_amount(value.amount),
            currency: CurrencyDto::from_domain(value.amount.currency()),
            as_of: value.as_of,
        }
    }
}

/// One instrument the owner holds, and what a quote said it was worth.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct HoldingValueDto {
    pub instrument: Uuid,
    /// The quantity across every account in the scope. The per-account keys
    /// stay on `accounts[].positions`.
    pub quantity: String,
    /// What the valuation policy decided for this instrument, whichever way it
    /// decided. Null only where an older rule's determination lost the
    /// observation it was made from.
    pub price: Option<HoldingPriceDto>,
    /// Null whenever the decision yields no figure this report can turn into
    /// money: an unvalued holding is **absent from the total, not valued at
    /// zero**. Zero is a number the owner would add up; null is a question, and
    /// `confidence` names it.
    pub value: Option<CalcMoneyDto>,
}

/// What the valuation policy decided for one holding.
///
/// The same decision, made by the same call, that the returns report publishes
/// for the same instrument on the same date: `selected` here and a
/// `selected_price` there are one observation, not two agreeing figures.
///
/// Three variants because there are three answers, and the last two are not
/// «null». A holding this report could not value says why it could not.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HoldingPriceDto {
    /// The policy chose an observation, with its full rationale.
    Selected {
        #[serde(flatten)]
        price: Box<SelectedPriceDto>,
    },
    /// The journal held only a determination an older rule had already made.
    /// It is reported, never re-derived: the event records the date the price
    /// was assigned to, not the date it was observed.
    LegacyDerived {
        /// Price per unit, as a decimal string.
        amount: String,
        currency: CurrencyDto,
        /// The date the price was assigned to.
        #[serde(with = "iso_date")]
        #[schema(value_type = String, format = Date)]
        as_of: Date,
        /// The determination the older rule recorded.
        quality: String,
    },
    /// Nothing was selected, and why: `no_observation`, `too_old`,
    /// `ambiguous_venue` or `ambiguous_candidate`.
    Uncovered { reason: String },
}

impl HoldingPriceDto {
    fn from_domain(decision: &PriceDecision) -> Option<Self> {
        match decision {
            PriceDecision::Selected(price) => Some(Self::Selected {
                price: Box::new(SelectedPriceDto::from_domain(price)),
            }),
            PriceDecision::LegacyDerived { quality, price } => {
                price.as_ref().map(|price| Self::LegacyDerived {
                    amount: price.price.inner().to_string(),
                    currency: CurrencyDto::from_domain(price.currency),
                    as_of: price.as_of,
                    quality: quality.code().to_owned(),
                })
            }
            PriceDecision::Uncovered(reason) => Some(Self::Uncovered {
                reason: holding_uncovered_reason(*reason).to_owned(),
            }),
        }
    }
}

/// Why the policy selected nothing.
///
/// The same words the returns report uses for the same four outcomes: a reader
/// comparing the reports must not have to translate between two vocabularies
/// for one refusal.
const fn holding_uncovered_reason(reason: CandidateUncoveredReason) -> &'static str {
    match reason {
        CandidateUncoveredReason::NoObservation => "no_observation",
        CandidateUncoveredReason::TooOld => "too_old",
        CandidateUncoveredReason::AmbiguousVenue => "ambiguous_venue",
        CandidateUncoveredReason::AmbiguousCandidate => "ambiguous_candidate",
        CandidateUncoveredReason::IncompatibleUnits => "incompatible_units",
    }
}

/// One account inside the snapshot: the class it was grouped under, and what it
/// holds.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AssetAccountDto {
    pub account: Uuid,
    /// The class the owner declared, or null where he has not.
    pub cash_class: Option<String>,
    pub cash: Vec<CashFigureDto>,
    pub positions: Vec<PositionQuantityDto>,
    /// The owner's latest stated securities value, echoed regardless of
    /// whether `positions.stated` still reads it — see
    /// `StatedSecuritiesValueDto`.
    pub stated_securities: Option<StatedSecuritiesValueDto>,
}

impl AssetSnapshotDto {
    /// The held-rows statement is a parameter for [`BalancesReportDto`]'s
    /// reason: `AssetSnapshot` is a core type.
    pub fn from_domain(
        snapshot: &AssetSnapshot,
        held_rows: &HeldRows,
        catalog: &ActionCatalog,
    ) -> Self {
        Self {
            // Asked of the snapshot itself. The transport neither folds the
            // rows nor decides what a caveat is: a register assembled here
            // could disagree with the answer printed beside it.
            confidence: ConfidenceDto::from_domain(&snapshot.confidence(), catalog),
            as_of: snapshot.as_of,
            cash: CashSideDto {
                classes: snapshot
                    .cash
                    .classes
                    .iter()
                    .map(|class| CashClassTotalDto {
                        cash_class: class.cash_class.clone(),
                        accounts: class
                            .accounts
                            .iter()
                            .map(|account| account.inner())
                            .collect(),
                        totals: class
                            .totals
                            .iter()
                            .copied()
                            .map(CashFigureDto::from_domain)
                            .collect(),
                    })
                    .collect(),
                totals: snapshot
                    .cash
                    .totals
                    .iter()
                    .copied()
                    .map(CashFigureDto::from_domain)
                    .collect(),
            },
            positions: PositionsSideDto {
                holdings: snapshot
                    .positions
                    .holdings
                    .iter()
                    .map(|holding| HoldingValueDto {
                        instrument: holding.instrument.inner(),
                        quantity: holding.quantity.0.inner().to_string(),
                        price: HoldingPriceDto::from_domain(&holding.price),
                        value: holding.value.as_ref().map(CalcMoneyDto::from_domain),
                    })
                    .collect(),
                incomparable_instruments: snapshot
                    .positions
                    .incomparable_instruments
                    .iter()
                    .map(|instrument| instrument.inner())
                    .collect(),
                split_refusals: snapshot
                    .positions
                    .split_refusals
                    .iter()
                    .map(UnprojectedPositionDto::from_domain)
                    .collect(),
                accounts_without_position_facts: snapshot
                    .positions
                    .accounts_without_position_facts
                    .iter()
                    .map(|account| account.inner())
                    .collect(),
                stated: snapshot
                    .positions
                    .stated
                    .iter()
                    .map(|entry| StatedSecuritiesDto {
                        account: entry.account.inner(),
                        amount: decimal_amount(entry.amount),
                        currency: CurrencyDto::from_domain(entry.amount.currency()),
                        as_of: entry.as_of,
                    })
                    .collect(),
                oldest_price_date: snapshot.positions.oldest_price_date,
                totals: snapshot
                    .positions
                    .totals
                    .iter()
                    .map(CalcMoneyDto::from_domain)
                    .collect(),
                stated_totals: snapshot
                    .positions
                    .stated_totals
                    .iter()
                    .map(|money| AmountDto::from_money(*money))
                    .collect(),
            },
            total: snapshot
                .total
                .iter()
                .map(CalcMoneyDto::from_domain)
                .collect(),
            unprojected_cash: snapshot
                .unprojected_cash
                .iter()
                .map(UnprojectedCashDto::from_domain)
                .collect(),
            accounts: snapshot
                .accounts
                .iter()
                .map(|row| AssetAccountDto {
                    account: row.account.inner(),
                    cash_class: row.cash_class.clone(),
                    cash: row
                        .cash
                        .iter()
                        .map(|cash| CashFigureDto::from_domain(CashFigure::for_account(*cash)))
                        .collect(),
                    positions: row
                        .positions
                        .iter()
                        .map(|(key, quantity)| PositionQuantityDto {
                            instrument: key.instrument.inner(),
                            quantity: quantity.0.inner().to_string(),
                        })
                        .collect(),
                    stated_securities: row
                        .stated_securities
                        .map(StatedSecuritiesValueDto::from_domain),
                })
                .collect(),
            population: PopulationDto::from_domain(&snapshot.population),
            held_rows: HeldRowsDto::from_domain(held_rows),
        }
    }
}

impl ReconciliationStatusDto {
    pub(crate) fn from_domain(status: &ReconciliationStatus) -> Self {
        Self {
            account: status.account().inner(),
            from: status.period().from,
            to: status.period().to,
            dimensions: Dimension::all()
                .into_iter()
                .map(|dimension| DimensionStatusDto {
                    dimension: dimension.code().to_owned(),
                    status: status.dimension(dimension).code().to_owned(),
                })
                .collect(),
            evidence: status
                .evidence()
                .iter()
                .map(EvidenceDto::from_domain)
                .collect(),
            outcomes: status
                .outcomes()
                .iter()
                .map(ClaimOutcomeDto::from_domain)
                .collect(),
            taints: status.taints().iter().map(TaintDto::from_domain).collect(),
        }
    }
}

/// Recorded income grouped by economic kind and native currency.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct IncomeByKindDto {
    /// Absent means the recorded income did not state a kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<IncomeKindDto>,
    /// Native-currency sum. No conversion or cross-currency sum is implied.
    pub amount: AmountDto,
}

/// Native-currency income totals, or the reason they cannot be computed.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ComputedIncomeByKindDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<Vec<IncomeByKindDto>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_computable: Option<NotComputableCodeDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl ComputedIncomeByKindDto {
    fn from_domain(value: &Computed<Vec<(Option<IncomeKind>, Money)>>) -> Self {
        match value {
            Computed::Value(totals) => Self {
                value: Some(
                    totals
                        .iter()
                        .map(|(kind, amount)| IncomeByKindDto {
                            kind: kind.map(IncomeKindDto::from_domain),
                            amount: AmountDto::from_money(*amount),
                        })
                        .collect(),
                ),
                not_computable: None,
                detail: None,
            },
            Computed::NotComputable { reason } => Self {
                value: None,
                not_computable: Some(NotComputableCodeDto::from_domain(reason)),
                detail: Some(describe(reason)),
            },
        }
    }
}

/// A position omitted from valuation because its lots could not be reconstructed.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UnprojectedPositionDto {
    pub account: Uuid,
    pub instrument: Uuid,
    pub event: Uuid,
    /// Machine-readable reason for the first failure affecting this position.
    pub code: PositionFailureCodeDto,
    /// Units stated by the event, when the failure is about quantity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested: Option<String>,
    /// Units held just before the event, when the failure is about quantity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available: Option<String>,
    /// The other instrument in a conversion that could not be projected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub related_instrument: Option<Uuid>,
    /// Source of the split or equivalent, for failures at a unit boundary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<Uuid>,
    /// Effective trading day of the affected unit boundary.
    #[serde(
        with = "iso_date::option",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<String>, format = Date)]
    pub effective_date: Option<Date>,
}

impl UnprojectedPositionDto {
    fn from_domain(failure: &iaam_core::projection::lots::UnprojectedPosition) -> Self {
        let quantities = failure.reason.quantities();
        let related_instrument = match failure.reason {
            iaam_core::projection::lots::PositionFailure::ConversionDependsOnUnprojectedPosition {
                instrument,
            } => Some(instrument.inner()),
            _ => None,
        };
        Self {
            account: failure.key.account.inner(),
            instrument: failure.key.instrument.inner(),
            event: failure.event.inner(),
            code: PositionFailureCodeDto::from_domain(&failure.reason),
            requested: quantities.map(|(requested, _)| requested.0.inner().to_string()),
            available: quantities.map(|(_, available)| available.0.inner().to_string()),
            related_instrument,
            source: failure
                .reason
                .split_boundary()
                .map(|(source, _)| source.inner()),
            effective_date: failure.reason.split_boundary().map(|(_, day)| day),
        }
    }
}

/// An account-and-currency cash balance omitted because a bond trade lacked accrued interest.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UnprojectedCashDto {
    pub account: Uuid,
    pub currency: CurrencyDto,
    pub instrument: Uuid,
    pub event: Uuid,
    /// Machine-readable refusal reason (`accrued_interest_unknown`).
    pub code: NotComputableCodeDto,
    pub detail: String,
}

impl UnprojectedCashDto {
    fn from_domain(failure: &iaam_core::projection::balances::UnprojectedCash) -> Self {
        let reason = NotComputable::AccruedInterestUnknown {
            account: failure.account,
            currency: failure.currency,
            instrument: failure.instrument,
        };
        Self {
            account: failure.account.inner(),
            currency: CurrencyDto::from_domain(failure.currency),
            instrument: failure.instrument.inner(),
            event: failure.event.inner(),
            code: NotComputableCodeDto::from_domain(&reason),
            detail: describe(&reason),
        }
    }
}

/// Return report.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ReturnsReportDto {
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub as_of: Date,
    /// The effective date of the earliest event these figures were folded over,
    /// or null where the population has none.
    ///
    /// **It is not the start of a window, and `as_of` is not its end.** The
    /// report's period is the whole history: everything the journal holds, up to
    /// the report date. A return over an arbitrary interval is not computed —
    /// it would need the contour's value at the start of that interval, and a
    /// value is known only as of the report date — so the two dates must not be
    /// read out as the ends of a period, and a period of his own is not a
    /// request this report can be asked to answer.
    #[serde(
        default,
        with = "iso_date::option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<String>, format = Date)]
    pub history_starts: Option<Date>,
    pub report_currency: CurrencyDto,
    pub contributed: ComputedDto,
    pub withdrawn: ComputedDto,
    pub terminal_value: ComputedDto,
    /// Subtotal excluding unvalued/uncovered positions and unresolved split-unit positions; never used for IRR.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_terminal_value: Option<ComputedDto>,
    #[serde(default)]
    pub unprojected_positions: Vec<UnprojectedPositionDto>,
    /// Account-and-currency cash pairs omitted because a bond trade lacked accrued interest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unprojected_cash: Vec<UnprojectedCashDto>,
    /// Recorded income grouped by kind and native currency over the history
    /// through `as_of`. These sums are not converted to `report_currency`.
    pub income_by_kind: ComputedIncomeByKindDto,
    /// Valuation before hypothetical exit costs and before tax.
    pub liquidation_value_before_exit_costs_and_tax: LiquidationEstimateDto,
    /// Bond position attributes (§5.1).
    pub bond_attributes: Vec<BondPositionAttributesDto>,
    /// Bond position metrics under each available scenario (§7.1).
    pub bond_metrics: Vec<BondPositionMetricsDto>,
    /// **Pre-tax return.** The field name deliberately includes the qualification:
    /// taxes are introduced in E5, and until then this value cannot be called
    /// «return» without qualification (§16.3).
    pub xirr_pre_tax: RateDto,
    pub applied_rules: AppliedRulesDto,
    pub data_quality: DataQualityDto,
}

/// The returns answer: the report, and the population it answered about.
///
/// The report's fields sit at the top level, exactly where they have always
/// sat, and `population` joins them. It is a separate type rather than a field
/// on `ReturnsReportDto` because the report is a conversion of
/// `iaam_core::returns::ReturnsReport`, which knows only the scope it was
/// folded over and cannot know what the owner has outside it. Constructing the
/// answer therefore **requires** the manifest: a response carrying the figures
/// without the population it computed them over cannot be built.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ReturnsAnswerDto {
    /// What would have to be true for these figures to be a complete statement
    /// of what the money earned, and which of those things are not. First, for
    /// the reason it is first on the balances answer.
    pub confidence: ConfidenceDto,
    #[serde(flatten)]
    pub report: ReturnsReportDto,
    /// The accounts this report covered, and the known accounts it did not.
    pub population: PopulationDto,
    /// The held rows these figures were folded over, and what they could not
    /// include. Always present: the empty block says the figures are the
    /// journal and nothing else.
    pub held_rows: HeldRowsDto,
}

impl ReturnsAnswerDto {
    #[must_use]
    pub fn from_domain(outcome: &ReturnsOutcome, catalog: &ActionCatalog) -> Self {
        Self {
            confidence: ConfidenceDto::from_domain(&outcome.confidence(), catalog),
            report: ReturnsReportDto::from_domain(&outcome.report),
            population: PopulationDto::from_domain(&outcome.population),
            held_rows: HeldRowsDto::from_domain(&outcome.held_rows),
        }
    }
}

/// Applied rules (§3.2, §6.1).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AppliedRulesDto {
    pub contour: Uuid,
    pub contour_version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lot_rule: Option<String>,
    pub fx_source: String,
    pub day_count: String,
    /// Permissible width of the rate interval — it also determines
    /// the declared error margin of the result.
    pub solver_rate_tolerance: String,
    pub solver_max_iterations: u32,
    /// The calculation window used to classify a balance as negative
    /// (§11). A threshold-dependent number must include that threshold
    /// alongside it: otherwise the classification cannot be reproduced.
    pub perimeter_settlement_window_days: u16,
}

impl ReturnsReportDto {
    #[must_use]
    pub fn from_domain(report: &ReturnsReport) -> Self {
        let rate = match &report.xirr {
            Computed::Value(outcome) => RateDto {
                value: format_rate(outcome.rate().value()),
                error_bound: format_rate(outcome.rate().error_bound()),
                iterations: outcome.rate().iterations(),
                day_count: outcome.day_count().code().to_owned(),
                not_computable: None,
                detail: None,
            },
            Computed::NotComputable { reason } => RateDto {
                value: String::new(),
                error_bound: String::new(),
                iterations: 0,
                day_count: report.applied_rules.day_count.code().to_owned(),
                not_computable: Some(NotComputableCodeDto::from_domain(reason)),
                detail: Some(describe(reason)),
            },
        };
        Self {
            as_of: report.as_of,
            history_starts: report.history_starts,
            report_currency: CurrencyDto::from_domain(report.report_currency),
            contributed: ComputedDto::from_dec(&report.contributed),
            withdrawn: ComputedDto::from_dec(&report.withdrawn),
            terminal_value: ComputedDto::from_dec(&report.terminal_value),
            partial_terminal_value: report
                .partial_terminal_value
                .as_ref()
                .map(ComputedDto::from_dec),
            unprojected_positions: report
                .unprojected_positions
                .iter()
                .map(UnprojectedPositionDto::from_domain)
                .collect(),
            unprojected_cash: report
                .unprojected_cash
                .iter()
                .map(UnprojectedCashDto::from_domain)
                .collect(),
            income_by_kind: ComputedIncomeByKindDto::from_domain(&report.income_by_kind),
            liquidation_value_before_exit_costs_and_tax: LiquidationEstimateDto::from_domain(
                &report.liquidation_value_before_exit_costs_and_tax,
            ),
            bond_attributes: report
                .bond_attributes
                .iter()
                .map(BondPositionAttributesDto::from_domain)
                .collect(),
            bond_metrics: report
                .bond_metrics
                .iter()
                .map(BondPositionMetricsDto::from_domain)
                .collect(),
            xirr_pre_tax: rate,
            applied_rules: AppliedRulesDto {
                contour: report.applied_rules.contour.0,
                contour_version: report.applied_rules.contour_version.0,
                lot_rule: report
                    .applied_rules
                    .lot_rule
                    .as_ref()
                    .map(|id| id.0.clone()),
                fx_source: report.applied_rules.fx_source.code().to_owned(),
                day_count: report.applied_rules.day_count.code().to_owned(),
                solver_rate_tolerance: report
                    .applied_rules
                    .solver_policy
                    .rate_tolerance
                    .to_string(),
                solver_max_iterations: report.applied_rules.solver_policy.max_iterations,
                perimeter_settlement_window_days: report
                    .applied_rules
                    .perimeter_policy
                    .settlement_window_days,
            },
            data_quality: DataQualityDto::from_domain(&report.data_quality),
        }
    }
}

/// Account.
///
/// Every optional field here is **absent** rather than null where the owner has
/// not said, and an account recorded before a field existed carries none of it.
/// Absent is the honest wire shape for "the owner has not said", and it keeps
/// every client written against an earlier response working unchanged.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AccountDto {
    pub id: Uuid,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub institution: Option<String>,
    /// The client's own label for the source this account's identity came from.
    /// Present exactly when `provider_account_id` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// What the source prints for this account. Opaque: iaam does not parse it,
    /// does not check its shape, and never renders it where a title belongs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cash_class: Option<CashAssetClassDto>,
    /// What the owner says a negative balance here would mean. Absent is «he
    /// has not said», and that account behaves exactly as it did before this
    /// field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub negative_balance_expectation: Option<NegativeBalanceExpectationDto>,
    /// Further identifiers reaching this same account. Two cards over one
    /// underlying account are one account with two aliases.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<AccountAliasDto>,
    /// The credential this account was created under. `Provenance::declared_by`'s
    /// own vocabulary, not a new word for the same idea — a token identifier,
    /// never accepted as input, and set once at creation from the request's own
    /// credential.
    ///
    /// Absent is «not recorded», never «created by the owner»: it is what
    /// every account created before this field existed reads back as, and a
    /// client that read it as agreement would hand an unattributed account to
    /// whoever asked first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_by: Option<Uuid>,
    /// Whether the owner, or the agent that declared this account, has said it
    /// should never have existed. `POST /v1/accounts/{id}/retraction` records
    /// that statement and, with `{"retracted": false}`, withdraws it and
    /// returns the account to standing (`iaam-o0oj`).
    ///
    /// **Always published, never omitted, exactly the way `TokenDto.revoked_at`
    /// and `BrokerAccessDto.revoked_at` publish a withdrawn credential's own
    /// state.** §2's row for this route states the same rule in the same
    /// words theirs do: the list answers with the whole population, retracted
    /// included. The alternative — dropping a retracted row from the list —
    /// is refused for the reason `docs/api/conventions.md` §6.6 already gives
    /// a report's population and the queue: an owner who cannot see the
    /// account cannot find the thing he must withdraw the statement over. A
    /// caller that wants only the live accounts, or only the retracted ones,
    /// asks `GET /v1/accounts?retracted=false` or `?retracted=true` rather
    /// than reading every row.
    ///
    /// **This reports the recorded statement, not the narrower set
    /// [`iaam_app::scenarios::retraction::retractions_that_hold`] computes
    /// for suppressing a report or the outstanding-work queue.** A retraction
    /// is refused while the account carries a business fact, but nothing
    /// refuses one arriving *afterwards* — the state `accept_retraction`
    /// cannot produce and the journal can. When that happens,
    /// `retractions_that_hold` drops the suppression so the fact reaches the
    /// queue and every report again, while this field keeps reading `true`:
    /// the owner said the account should never have existed, and a fact
    /// landing on it later contradicts him, not this row. Reading it back to
    /// `false` on his behalf would resolve that contradiction silently in
    /// favour of the claim that turned out to be wrong — the same failure
    /// §6.4 refuses to let a retirement commit against real money. The
    /// difference between the two readings is his to see, not this row's to
    /// smooth over.
    pub retracted: bool,
}

/// One alias of an account, valid over a half-open interval.
///
/// `valid_to` absent is an open-ended interval. A card that stopped working is
/// an alias whose `valid_to` is set: there is no binding lifecycle, so an
/// expired, a reissued, a blocked and a closed card are the same fact here.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AccountAliasDto {
    /// Opaque for the same reason `provider_account_id` is opaque.
    pub value: String,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub valid_from: Date,
    #[serde(
        default,
        with = "iso_date::option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<String>, format = Date)]
    pub valid_to: Option<Date>,
}

/// The class of cash an account holds, as the owner declares it.
///
/// **A grouping label, and nothing branches on it.** Report grouping reads it to
/// render a heading; no rule, no projection, no classification, no validation
/// and no refusal reads it. In particular it must not be used to decide which
/// negative balances are impossible — that is a separate need with a separate
/// declaration, `negative_balance_expectation`, and deriving either from the
/// other is a branch this API deliberately does not make.
///
/// Cash only: `brokerage` and `security_position` are deliberately not values,
/// because a position on an instrument is what the journal records and needs no
/// declaration. Unset is a value — "not stated" — expressed by the field's
/// absence, and it is never inferred from a title or a transaction pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CashAssetClassDto {
    Deposit,
    Savings,
    CardAccount,
    Wallet,
}

impl CashAssetClassDto {
    #[must_use]
    pub const fn to_domain(self) -> CashAssetClass {
        match self {
            Self::Deposit => CashAssetClass::Deposit,
            Self::Savings => CashAssetClass::Savings,
            Self::CardAccount => CashAssetClass::CardAccount,
            Self::Wallet => CashAssetClass::Wallet,
        }
    }

    #[must_use]
    pub const fn from_domain(class: CashAssetClass) -> Self {
        match class {
            CashAssetClass::Deposit => Self::Deposit,
            CashAssetClass::Savings => Self::Savings,
            CashAssetClass::CardAccount => Self::CardAccount,
            CashAssetClass::Wallet => Self::Wallet,
        }
    }
}

/// What the owner expects a negative balance on an account to mean.
///
/// **A warning, never a constraint.** An earlier draft had the owner record that
/// an account *cannot be overdrawn*, and he corrected it: a technical overdraft
/// on a debit card is real and ordinary. Nothing in iaam
/// refuses a request, drops a row, suppresses a figure or fails a check on this
/// value. The only thing it does is set `contradicts_expectation` beside a
/// figure the report states either way.
///
/// **It is not derived from `cash_class`, and `cash_class` is not derived from
/// it.** Merging them by name — «a savings account cannot be overdrawn,
/// therefore warn» — is wrong on the first ordinary technical overdraft. Two
/// values, two consumers: the class reaches a report heading, this reaches a
/// warning.
///
/// The field's absence is «the owner has not said», which is a third state and
/// is never filled in by inference from a title, a class or a transaction
/// pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum NegativeBalanceExpectationDto {
    /// A negative balance here would probably be an error.
    Unexpected,
    /// A negative balance here is ordinary — a credit line, a margin balance.
    Ordinary,
}

impl NegativeBalanceExpectationDto {
    #[must_use]
    pub const fn to_domain(self) -> NegativeBalanceExpectation {
        match self {
            Self::Unexpected => NegativeBalanceExpectation::Unexpected,
            Self::Ordinary => NegativeBalanceExpectation::Ordinary,
        }
    }

    #[must_use]
    pub const fn from_domain(expectation: NegativeBalanceExpectation) -> Self {
        match expectation {
            NegativeBalanceExpectation::Unexpected => Self::Unexpected,
            NegativeBalanceExpectation::Ordinary => Self::Ordinary,
        }
    }
}

/// The outstanding-work queue, and where each of the four reports stands
/// because of it.
///
/// An object rather than a bare array of items, and the second field is the
/// whole reason: which reports nothing outstanding stands in the way of is
/// stated by the **absence** of items, and an absence is the one thing no item
/// can state. A client that wants only the queue reads `items` and is where it
/// was.
///
/// The two fields are the same computation read in two directions. Every item
/// under `items` declares which reports its work stands in the way of; `reports`
/// is that mapping folded the other way, over exactly these items, so the two
/// cannot disagree.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ActionsResponseDto {
    /// The work this owner's stored state needs, most urgent first: the fold
    /// over accounts, contours, scope exclusions, transfer statements, import
    /// sessions and classification rules — and not the diagnostics a report
    /// computes over one contour and one interval, which each report publishes
    /// for itself.
    ///
    /// An empty list here therefore says that no such work is outstanding, and
    /// each standing below names the call that states the rest.
    pub items: Vec<ActionDto>,
    /// The four reports this API computes, each with what stands between the
    /// owner and it. Always all four, in the order `asset_snapshot`,
    /// `money_flow`, `returns`, `reconciliation` — a client enumerating them
    /// never has to ask whether a missing report was answerable or forgotten.
    pub reports: Vec<ReportStandingDto>,
}

/// One of the four reports, and the outstanding items standing between the
/// owner and it.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ReportStandingDto {
    /// Which report: one of `asset_snapshot`, `money_flow`, `returns`,
    /// `reconciliation`. The same four names each item's `goals` is drawn from
    /// and each report's confidence register publishes for itself, so a client
    /// joins the three on them.
    pub goal: String,
    /// What this report answers, in one line.
    ///
    /// Published beside the code because the code is this system's word and not
    /// a reader's: a caller showing a person which reports it can produce for
    /// him cannot show him `money_flow`. It fixes what has to be conveyed and
    /// not the words to convey it in — a caller that says this in his language
    /// and his register is using the sentence correctly, not ignoring it.
    pub answers: String,
    /// The `id` of every item under `items` standing between the owner and this
    /// report, in the same order they appear there, so the first named is the
    /// most urgent.
    ///
    /// Named rather than counted. A client told that two items stand in the way,
    /// and not which two, has to scan the queue for them — and the identifiers
    /// are in the same response already. For the same reason there is no
    /// separate flag saying the report is unobstructed: it would be this list's
    /// own emptiness published a second time, and the two could then disagree.
    ///
    /// Always present, empty array included. **Empty means nothing in this queue
    /// stands in the way of this report, and it means only that.** It is not a
    /// promise that the report will answer him fully: a report publishes what it
    /// is silent or partial about in its own confidence register, which this
    /// queue neither reads nor summarises. A caller relaying an empty list says
    /// that nothing outstanding stands in the way of this one — never that this
    /// one is ready.
    ///
    /// **Non-empty means only that the named items stand in the way of this
    /// report's next step; it is not a refusal and does not say the report cannot
    /// answer.** The report still answers when called, and its own confidence
    /// register says whether that answer is complete, silent about something, or
    /// partial. A caller reading only this queue must not turn a non-empty list
    /// into "unavailable", and must reach the report itself to read that register.
    ///
    /// An item that blocks the queue outright stands in the way of all four and
    /// appears in all four lists, even though its own `goals` is empty. The two
    /// fields answer different questions: `goals` says which reports an item's
    /// work is required for, and a blocking item stops the next call rather than
    /// any one report — so it stands in the way of every report by standing in
    /// the way of everything.
    pub blocked_by: Vec<String>,
    /// The call that produces this report, whose response carries that report's
    /// own diagnostics and its confidence register.
    ///
    /// Every standing names one. The two halves of this response answer
    /// different questions: `blocked_by` grades the setup work under `items`,
    /// and the diagnostics standing between the owner and a complete answer are
    /// computed over one contour and one interval, which this queue holds
    /// neither of. So a standing with an empty `blocked_by` says that no item
    /// here stands in the way, and this is where a caller goes to read what the
    /// report still says about itself.
    ///
    /// Addressed and spelled exactly as a caveat's `closed_by`, so a client that
    /// reads one reads the other with the same code — see [`ClosingOperationDto`].
    pub answered_by: ClosingOperationDto,
}

impl ReportStandingDto {
    #[must_use]
    pub fn from_domain(standing: &ReportStanding, catalog: &ActionCatalog) -> Self {
        Self {
            goal: standing.goal().code().to_owned(),
            answers: standing.goal().answers().to_owned(),
            blocked_by: standing.blocked_by().to_vec(),
            // Resolved through the goal-to-route mapping the catalog document
            // links each goal by, never spelled here: an address a client cannot
            // follow is the failure `ActionCatalog::from_openapi` refuses.
            answered_by: ClosingOperationDto::from_operation(catalog.answering(standing.goal())),
        }
    }
}

/// One computed action.
///
/// `GET /v1/actions` returns these under `items`, beside the fold of them that
/// says where each of the four reports stands. The envelope holds no version of
/// the policy the items were computed under: there was such a field, it was the
/// literal `1` written at the one place the response was built, derived from
/// nothing and bumped by nothing, and a client invited to branch on it would
/// have branched never. Three further responses embed these items with no
/// version beside them — the reconciliation answer, the broker sync outcome, the
/// money-flow report — so the promise was not made consistently either.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ActionDto {
    pub id: String,
    pub kind: String,
    pub category: String,
    /// The reports this item stands between the owner and.
    ///
    /// Non-empty exactly when `category` is `required_for_goal`, and empty —
    /// so, absent from the response — for every other category. A blocking item
    /// stops the next call rather than a report, a recommendation stops nothing,
    /// and a fact stops nothing.
    ///
    /// Published beside `category` rather than folded into it, because the
    /// category is a wire string a client already switches on and the goals are
    /// a set it filters by. A client asking "what stands between me and an asset
    /// snapshot" keeps the items whose `goals` hold `asset_snapshot`, and gets a
    /// shorter list than the queue — which is the whole point: the required
    /// items were previously indistinguishable, so the queue read as a
    /// precondition on everything, which is not what any of it does.
    ///
    /// The vocabulary is closed and is exactly four values, in this order:
    /// `asset_snapshot`, `money_flow`, `returns`, `reconciliation`. They name
    /// the four reports this API computes, and the goals a report publishes for
    /// itself use the same four names.
    ///
    /// Always present, empty array included, for the reason
    /// `a_clean_instance_carries_actions_present_and_empty` gives about the
    /// list that holds these items: an absent key is indistinguishable from a
    /// bug, while `[]` says this item stands in the way of no report at all —
    /// which is a fact about a blocking item, and one a client should be able
    /// to read rather than infer.
    ///
    /// The fold the other way — which of the four reports the whole queue leaves
    /// unobstructed, and which items stand in the way of the rest — is published
    /// once beside these items, under `reports`. A blocking item is the one case
    /// where the two do not line up field for field, and `blocked_by` says why.
    #[serde(default)]
    pub goals: Vec<String>,
    /// Whether this item wants something, in one word.
    ///
    /// **`settled` wants nothing, and it is not work.** The owner decided
    /// something, and the item says what his decision left standing — the
    /// records it keeps out of every report, and why. The only call it
    /// publishes is the withdrawal of that decision, which is his to send. Show
    /// it when he asks what has been decided; do not raise it as work, do not
    /// collect a field for it, and do not go looking for what it is holding up,
    /// because nothing is.
    ///
    /// It is not the word for «no call in this API touches this». An item that
    /// publishes no way out at all is a different statement, and reading a
    /// decision of his as one of those turns something he settled into a gap
    /// somebody keeps trying to close.
    pub state: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_scope: Option<String>,
    /// What the item is about, when it is about one thing. Absent on the
    /// existential items — «no account exists», «no contour exists» — which name
    /// nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<ActionSubjectDto>,
    pub target: ActionTargetDto,
}

/// One journal or standing decision in the owner's bounded review.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DecisionDto {
    pub operation: String,
    pub actor: Option<DecisionActorDto>,
    pub subject: String,
    pub decision: serde_json::Value,
    pub undo: String,
    #[serde(rename = "recordedAt")]
    pub recorded_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DecisionActorDto {
    pub id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

impl DecisionDto {
    #[must_use]
    pub fn from_domain(record: &DecisionRecord) -> Self {
        Self {
            operation: record.operation.clone(),
            actor: record.declared_by.map(|id| DecisionActorDto {
                id: id.inner(),
                scope: record.actor_scope.map(|scope| scope.code().to_owned()),
            }),
            subject: record.subject.clone(),
            decision: record.decision.clone(),
            undo: record.undo.clone(),
            recorded_at: record.recorded_at.clone(),
        }
    }
}

/// The typed subject of an action.
///
/// A field of its own rather than a name buried in `reason`: `id` is opaque by
/// contract and `reason` is a sentence, so a client that wants the items about
/// one account had no way to select them without parsing prose.
///
/// An account subject carries the owner's own name for the account beside the
/// identifier, under the naming rule in `docs/api/conventions.md` §3. The queue
/// is the surface that rule was written for: a client is handed a dozen items,
/// one per account, and nothing else in the response says which account any of
/// them is about. Before the name travelled with the item, reading the queue
/// meant a second request to `GET /v1/accounts` and a join the client was left
/// to perform — and an item the owner cannot name is an item he cannot act on.
///
/// The pair is built in `iaam_app::actions`, where the item is built, and not
/// joined here. See `iaam_app::actions::AccountSubject` for why: `reason`
/// already interpolates the title, and a name joined from a second read of the
/// store could contradict the sentence printed beside it.
///
/// An event has no name. `Event` stays a bare identifier because nothing the
/// owner said names one — the id is the whole of its identity, and the item's
/// `reason` states what the event is.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ActionSubjectDto {
    Account {
        id: Uuid,
        /// What the owner calls this account.
        title: String,
        /// The institution he said holds it, when he said. Absent means he has
        /// not said, never that the account has none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        institution: Option<String>,
    },
    Event {
        id: Uuid,
    },
}

/// The tagged target of an action.
///
/// `options` is the third shape and the reason it exists is drift. An action
/// whose `reason` named two ways to close it could publish only one, so a client
/// that reads `target` as the contract — which is what `target` is for — could
/// act on that one and never learn the other existed without reading prose and
/// searching the specification. Each option carries its own `request`, because
/// two ways out of one state are two calls wanting different fields.
///
/// A separate variant rather than an `options` array on every target: most
/// actions genuinely have one way out or none, and `operation` and `none` keep
/// exactly the shape they had for them.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ActionTargetDto {
    Operation {
        #[serde(rename = "operationId")]
        operation_id: String,
        method: String,
        path: String,
        /// The component schema the call's body answers to. Absent for a call
        /// that takes no body — see [`crate::action_catalog::ActionOperation`].
        #[serde(rename = "requestSchema", skip_serializing_if = "Option::is_none")]
        request_schema: Option<String>,
        /// The narrowest token scope that reaches this call: `owner` or `agent`.
        ///
        /// **Per resolution, because the authority is a property of the call.**
        /// An item's own `required_scope` is a summary derived from its
        /// resolutions. A scope-filtering caller can therefore see every item
        /// that has at least one reachable remedy, while the selected
        /// resolution still carries its own floor.
        ///
        /// **A floor, not a promise the call will succeed.** It is the scope the
        /// transport checks before it reads anything else; a route may still refuse
        /// for what the request says or for what the journal holds, and one route
        /// may gate a second act inside itself — answering an import question
        /// admits an agent and writes no standing rule for one. See
        /// `docs/api/conventions.md` §4.
        #[serde(rename = "requiredScope")]
        required_scope: String,
        request: RequestPlanDto,
    },
    /// Two or more admissible resolutions, in the order the item offers them.
    ///
    /// Ordered, not ranked: the first is the ordinary answer and none of them is
    /// a default the caller may take without the owner.
    Options {
        options: Vec<ResolutionOptionDto>,
    },
    None,
}

/// One admissible way to close an action.
///
/// The body of [`ActionTargetDto::Operation`] as a value, so that one resolution
/// among several is described exactly as the sole resolution of another action
/// is, and a client needs one reader for both.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ResolutionOptionDto {
    #[serde(rename = "operationId")]
    pub operation_id: String,
    pub method: String,
    pub path: String,
    /// The component schema the call's body answers to. Absent for a call that
    /// takes no body — see [`crate::action_catalog::ActionOperation`].
    #[serde(rename = "requestSchema", skip_serializing_if = "Option::is_none")]
    pub request_schema: Option<String>,
    /// The narrowest token scope that reaches this call: `owner` or `agent`.
    ///
    /// **Per resolution, because the authority is a property of the call.**
    /// An item's own `required_scope` is a summary derived from its
    /// resolutions. A scope-filtering caller can therefore see every item
    /// that has at least one reachable remedy, while the selected
    /// resolution still carries its own floor.
    ///
    /// **A floor, not a promise the call will succeed.** It is the scope the
    /// transport checks before it reads anything else; a route may still refuse
    /// for what the request says or for what the journal holds, and one route
    /// may gate a second act inside itself — answering an import question
    /// admits an agent and writes no standing rule for one. See
    /// `docs/api/conventions.md` §4.
    #[serde(rename = "requiredScope")]
    pub required_scope: String,
    pub request: RequestPlanDto,
}

/// Request fields that the policy cannot fill.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RequestPlanDto {
    /// Request fields the policy has already filled in, as wire name to value.
    ///
    /// **Spread into the request body and never shown to the owner**
    /// (`iaam-ytvf`). Every entry is either a path segment of the route or a
    /// value this instance worked out — the account a session is for, the
    /// composition a perimeter would have, the identifier a document printed —
    /// and none of it is a question. An agent that relayed a preset to the
    /// owner showed him a filled-in field he has no business seeing; the fields
    /// to put to him are the `missing` ones marked `owner`, and each of those
    /// carries the question to ask.
    ///
    /// A plain map of values rather than objects carrying a reason apiece, and
    /// §5 of `docs/api/conventions.md` is why: this is the shape the write route
    /// accepts, so a client copies it into the body unchanged. Wrapping each
    /// value would oblige every client to unwrap it, and would buy a per-entry
    /// explanation nobody is meant to read out.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub preset: BTreeMap<String, serde_json::Value>,
    pub missing: Vec<MissingInputDto>,
}

/// One missing request field, its source, and what to ask the owner about it.
///
/// `provided_by` is a vocabulary and not a bare string. It arrived as one, with
/// three codes written out in the transport and nothing in the document to say
/// what any of them meant, and a reader who could not see that the word names
/// the *holder* of the value read it as naming the *work* of obtaining one —
/// and concluded a fourth code was missing (`iaam-k6l7`).
///
/// `prompt` is what a client shows a person. It arrived because the field had
/// nothing of the sort: an agent relaying an item to the owner had the pointer
/// and this schema's own descriptions, which are written for whoever implements
/// a client, and so it showed him a wire field name (`iaam-ytvf`).
///
/// **The fields of one `request` may be put to the owner together, and a client
/// that asks them one at a time is being slower than it has to be**
/// (`iaam-zxc6`). Each field keeps its own words — that is what stops one
/// sentence being written for four fields and then having to be taken apart
/// again — and «its own words» is not «its own exchange». `missing` is one
/// call's fields, in the order to ask them, and a client holds all of it before
/// it says anything to him, so show them at once and send one request. Read
/// `optional` while you do: a field the call is accepted without is offered with
/// a way past it.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MissingInputDto {
    pub pointer: String,
    pub provided_by: ProvidedByDto,
    /// The question to put to the owner about this field, in his words.
    ///
    /// Present whenever `provided_by` is `owner`, and absent otherwise: nobody
    /// is asked about a field a document or the client itself supplies, so
    /// there is nothing to ask. It is what a person is shown — `pointer` and the
    /// descriptions in this schema are for whoever writes a client, and showing
    /// either of those to the owner is the defect this field closes.
    ///
    /// One field of one call has one question, whichever queue item raises it,
    /// because it is read from a single vocabulary in the domain rather than
    /// written per item. Where a question needs something only the item knows —
    /// the string a document printed — it is already in the wording.
    ///
    /// Absent on an `owner` field means the question itself is under review: the
    /// field exists for the implementation's sake and whether a person should be
    /// asked for it at all is undecided. Do not write one for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<OwnerQuestionDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidates: Option<Vec<AccountCandidateDto>>,
    /// The literal values this field admits, when it admits a closed set.
    ///
    /// Absent where the field is not a choice. Distinct from `candidates`,
    /// which offers accounts for a field whose type is an account; an
    /// alternative is a value of this field itself.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alternatives: Vec<InputAlternativeDto>,
    /// Whether this call is accepted with the field absent.
    ///
    /// Absent means `false`, which is the safe reading: the call is refused
    /// without it. `true` is a statement about **this route** — it takes the
    /// request with the field left out — and it is not the item saying the
    /// answer does not matter. What leaving it out costs is in `prompt`'s
    /// `consequence`, and an optional question is put to the owner with that
    /// sentence and a way past it, never as a field he must fill before
    /// anything can happen.
    ///
    /// The queue could say nothing of the sort, so a client put every field to
    /// him as though the call would fail without it, and he was held up over one
    /// that no figure anywhere reads (`iaam-4fsw`).
    ///
    /// **`false` is not «the schema requires it».** A route may refuse a request
    /// for a field its own schema marks optional — a reason is required for one
    /// disposition and refused for another — so this says what the route does
    /// and the schema's `required` list says what the shape demands. Where they
    /// differ, this one is the one to act on.
    #[serde(default, skip_serializing_if = "is_not_set")]
    pub optional: bool,
    /// One answer this instance proposes for this field and every item like it.
    ///
    /// Absent where nothing is proposed. Present, it is a **question**, not a
    /// filled-in field: read its `question` out to the owner, and write its
    /// `value` into this request only if he agrees. Nothing is recorded until he
    /// does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<ProposedAnswerDto>,
}

/// Whether a flag was set, for `skip_serializing_if`.
///
/// So that a client reading the queue before this field existed reads exactly
/// what it read before: an absent flag and a `false` one are the same statement,
/// and the safe one.
fn is_not_set(flag: &bool) -> bool {
    !*flag
}

/// One answer the owner may give once, over every item it would fill.
///
/// **The unit of his decision is not the unit of the item** (`iaam-hdr7`). The
/// queue raises one item per account, because an account created for one name
/// does not settle another. But a person deciding about seven names printed by
/// one bank makes one decision, not seven, and had no way to say so: he was put
/// through two questions per name until he interrupted and answered all of them
/// at once, twice over.
///
/// **This is a question and not a preset.** `preset` is the request already
/// filled in and is never read out to him; a proposal exists to be read out.
/// Show him `question` — both halves of it, as with any other — and write
/// `value` into this field only if he agrees. If he does not, the field's own
/// `prompt` is the question to ask him instead, one item at a time.
///
/// **`covers` names every item one answer fills, this one included, and it is
/// complete.** An item that cannot take the answer is in no set rather than
/// quietly left out of one, so applying this beyond the items named is going
/// outside the offer. Where he agrees, send one call per item named, taking each
/// item's own `value`: one decision does not mean one value — «call them what
/// the statement calls them» writes a different string into each request.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ProposedAnswerDto {
    /// What is proposed for **this** item's field. Write it only if he agrees.
    pub value: String,
    /// The one question to put to him about the whole set.
    pub question: OwnerQuestionDto,
    /// Every item this one answer fills this field of, by their action ids.
    ///
    /// Never fewer than two: one item is one question, and a set of one would be
    /// a set to take apart to find what was already there.
    pub covers: Vec<String>,
}

/// One admissible value of a missing input, and what choosing it then needs.
///
/// `requires` is why an alternative is an object and not a bare string: some
/// values need a further field that the others do not, and a flat list of words
/// would either look complete when it is not, or make every such field required
/// for every value.
///
/// Deliberately not [`AnswerAlternativeDto`], which the ingest and session
/// responses publish. That one answers "what may be said to this question" and
/// says `needs_account: true`; this one answers "what goes in which request
/// field, and what else that value then needs", and names the accounts. A queue
/// item that only said an account was needed would leave the caller to find out
/// which are eligible somewhere else.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct InputAlternativeDto {
    /// The value written at the parent's pointer.
    pub value: String,
    /// Fields that become required only if this alternative is chosen.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<RequiredInputDto>,
    /// What choosing this value does, where the word does not say it.
    ///
    /// Absent for a vocabulary that explains itself — a channel, a disposition.
    /// Present on the answers to an import question, where it is the same
    /// sentence `AnswerAlternativeDto.consequence` carries, from the same
    /// source: a queue item that offered seven words and no stakes would leave
    /// an agent reading only the queue to guess what it is asking the owner to
    /// decide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consequence: Option<String>,
}

/// One question put to the owner, and what his answer changes.
///
/// **Two strings and not one sentence**, and the split is the owner's rule
/// rather than a preference: a question is to be asked in words he uses, saying
/// what it is for and what his decision changes, and the third of those is the
/// one that gets dropped when it is a clause at the end of a sentence that
/// already reads as finished. A client that renders only `ask` has dropped it,
/// and an item that told him a name was his own to change and said nothing else
/// is what this field exists because of (`iaam-ytvf`).
///
/// `consequence` is the same word `InputAlternativeDto` uses one type away, and
/// the same idea: what is different depending on how this is answered. There it
/// belongs to one value of a closed choice; here it belongs to the field, and it
/// may differ between two items asking for the same field — what a rename costs
/// is not the same on an account a document already identifies as on one it does
/// not. `ask` does not differ that way.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OwnerQuestionDto {
    /// What he is asked, and why he is being asked it. Show this to him.
    pub ask: String,
    /// What is different depending on how he answers. Show this to him too.
    ///
    /// Never «this is yours to decide» and never «you can change it later»:
    /// both are true of nearly every field the owner fills in, so neither says
    /// anything about this one. Where nothing turns on the answer it says so
    /// and names the one case where something would.
    pub consequence: String,
}

impl OwnerQuestionDto {
    /// The two halves as the application wrote them.
    ///
    /// One conversion, because there are now two publishers of a question put to
    /// the owner — a queue item's missing field, and the standing decision a
    /// session offers (decision 0029) — and a second copy of these two lines is
    /// a second place that could decide to send only one of them.
    #[must_use]
    pub fn from_domain(question: &OwnerQuestion) -> Self {
        Self {
            ask: question.ask.clone(),
            consequence: question.consequence.clone(),
        }
    }
}

/// A field one alternative requires. It carries no alternatives of its own.
///
/// `MissingInputDto` without the `alternatives`, so the two do not nest. A
/// required field that were itself a closed choice would be a second question
/// asked before the first is answered, and the mutually recursive schemas would
/// not terminate.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RequiredInputDto {
    pub pointer: String,
    pub provided_by: ProvidedByDto,
    /// The question to put to the owner, read exactly as on `MissingInputDto`.
    ///
    /// This type carries it for the same reason and not by symmetry: its one
    /// field today names one of the owner's accounts, and «which of your
    /// accounts» is a question for a person however closed the set is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<OwnerQuestionDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidates: Option<Vec<AccountCandidateDto>>,
}

/// An account that can be selected for a contour.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AccountCandidateDto {
    pub id: Uuid,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub institution: Option<String>,
}

/// Where an account stands relative to the owner's reporting perimeter.
///
/// Three values, because two are not enough. An account may be inside a
/// contour, outside every contour on purpose — a counterparty's, a closed one,
/// one the owner does not want reported — or waiting for him to say which. The
/// third is the state a newly created account is in, and the one the action
/// queue asks about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AccountScopeDispositionDto {
    Inside,
    Outside,
    Undecided,
}

/// An account's current disposition.
///
/// `title` and `institution` travel with `account` under the naming rule in
/// `docs/api/conventions.md` §3. This answer exists to be read back to the
/// owner — «is this one inside your perimeter, and if not, why» — and it names
/// exactly one account, so nothing else in it says which.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AccountScopeDto {
    pub account: Uuid,
    /// What the owner calls this account.
    pub title: String,
    /// The institution he said holds it, when he said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub institution: Option<String>,
    pub disposition: AccountScopeDispositionDto,
    /// The owner's reason, present only for `outside`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The contours naming this account. Empty unless the disposition is
    /// `inside`, and the reason it is returned: «inside» is not a stored flag
    /// but a fact of the contour composition, and the answer says whose.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contours: Vec<Uuid>,
}

/// Recording the owner's decision about one account.
///
/// `inside` is not accepted here. Membership is the contour's composition, and
/// writing it twice — once as a version and once as a flag on the account —
/// would create two answers to one question. The route says so rather than
/// silently accepting a value it cannot honour.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RecordAccountScopeRequest {
    pub disposition: AccountScopeDispositionDto,
    /// Required for `outside` and refused for `undecided`. A perimeter decision
    /// without a reason is indistinguishable, a year later, from an oversight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The binding between one of the owner's accounts and the broker's own
/// account number for it (`iaam-xzz5.3.2`).
///
/// The number is the broker's own word for the account, carried exactly as he
/// prints it: opaque here, shape-checked by nobody, and the only thing a
/// broker channel can be asked for. One number names at most one of the
/// owner's accounts per broker — binding it elsewhere is refused, which is
/// what keeps a sync from filing one broker's rows onto two accounts.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct BrokerAccountBindingDto {
    pub account: Uuid,
    pub broker: String,
    pub broker_account: String,
}

/// The number to bind. Restating it replaces the number that stood: the
/// owner's correction is the word that stands, the same upsert the contour
/// declaration and the scope decision use.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct BrokerAccountBindingRequest {
    pub broker_account: String,
}

/// Which day the broker's portfolio answer describes.
///
/// `requested` — the channel answered for the date the sync asked about.
/// `current` — the channel reports its present holdings whatever was asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PortfolioAsOfDto {
    Requested,
    Current,
}

/// A decimal amount with its currency, exactly as one of the two sources
/// stated it: the broker's price for one instrument, or its accrued coupon.
///
/// A string rather than a number because the answer's precision is part of
/// what was said: a bond price may carry more decimals than a currency's
/// minor unit, and rounding it here would silently change the broker's own
/// figure.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct QuotedAmountDto {
    pub value: String,
    pub currency: CurrencyDto,
}

impl QuotedAmountDto {
    fn from_domain(value: &iaam_core::money::PerUnitAmount) -> Self {
        Self {
            value: value.value().inner().to_string(),
            currency: CurrencyDto::from_domain(value.currency()),
        }
    }
}

/// One position as the broker reported it, beside the journal's quantity.
///
/// The broker's figures and the journal's are kept apart on purpose. `value`
/// is the only derived number here, and it is present only where the broker's
/// price is money per unit; `value_withheld` names the reason where it is not
/// (a bond's price is a percentage of its nominal, a fund's is its net asset
/// value). A zero never stands in for an unknown.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct BrokerSnapshotPositionDto {
    pub instrument: Uuid,
    /// `instrumentType` as the broker named it, uninterpreted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instrument_type: Option<String>,
    /// The broker's quantity in instrument units.
    pub quantity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity_lots: Option<String>,
    /// The broker's blocked flag (`blocked`); absent when the answer stated
    /// none. This is not `blockedLots`: the flag marks the position blocked
    /// at the exchange, the lots count the part encumbered by open orders.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked: Option<bool>,
    /// `blockedLots`, in lots — the broker's own unit for the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_lots: Option<String>,
    /// This position's quantity when the broker did not report it blocked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_quantity: Option<String>,
    /// This position's quantity when the broker reported it blocked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_quantity: Option<String>,
    /// The broker's own current price for one instrument.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_price: Option<QuotedAmountDto>,
    /// The broker's accrued coupon per instrument.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accrued_coupon: Option<QuotedAmountDto>,
    /// `quantity × current price`, where the price is money per unit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<CalcMoneyDto>,
    /// The code naming why `value` is absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value_withheld: Option<String>,
    /// The code's sentence, naming what the answer does not carry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value_withheld_detail: Option<String>,
    /// The quantity the journal reconstructs for this account and instrument.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub journal_quantity: Option<String>,
    /// `journal − broker`, when the journal holds a row for the instrument.
    /// Absent — not zero — when it does not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub difference: Option<String>,
}

/// A comparison on the original certified cut; absent quantities are not zero.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct BrokerPositionComparisonDto {
    pub instrument: Uuid,
    pub expected: Option<String>,
    pub observed: Option<String>,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<UnprojectedPositionDto>,
    /// Journal-only remainder at the sync interval's end, not at an unproven broker cut.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub journal_split_remainder: Option<String>,
}

/// One side of the blocked/available split, with its definition.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct BrokerSnapshotSideDto {
    /// What this side counts, so the two totals cannot be read as a partition
    /// of values they do not partition.
    pub definition: String,
    pub positions: usize,
    /// Summed in instrument units.
    pub quantity: String,
    /// The values this side's positions carried, summed per currency. This
    /// answer never converts between currencies.
    pub value: Vec<CalcMoneyDto>,
}

/// One position whose value this answer does not carry.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct NotValuedPositionDto {
    pub instrument: Uuid,
    pub reason: String,
}

/// The broker's latest portfolio answer beside the journal's positions
/// (`iaam-xzz5.8`).
///
/// Read-only and already fetched: this answer opens no broker channel and
/// writes nothing. `observed_at` is the moment the transport first saw the
/// answer, so a snapshot served from the transport's cache is visibly older
/// than the request. The journal's valuation remains the price board's; the
/// broker's price is published as the broker's price and never substituted.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct BrokerSnapshotDto {
    pub account: Uuid,
    pub broker: String,
    /// The channel's source identity, as the sync recorded it.
    pub source: String,
    pub as_of: PortfolioAsOfDto,
    /// The answer's own UTC day, when the transport gave one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_on: Option<String>,
    /// Gateway receipt, not the broker-effective position time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<String>,
    /// A broker-certified position-effective moment, if supplied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_effective_at: Option<String>,
    /// The original certified window, if the broker did not supply a cut.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_window: Option<[String; 2]>,
    /// The interval the sync that stored this answer covered.
    pub range_from: String,
    pub range_to: String,
    /// The Moscow day of the certified cut or start of the window.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub journal_as_of: Option<String>,
    pub positions: Vec<BrokerSnapshotPositionDto>,
    pub comparisons: Vec<BrokerPositionComparisonDto>,
    pub blocked: BrokerSnapshotSideDto,
    pub available: BrokerSnapshotSideDto,
    /// The broker's blocked lots, summed; absent when no position named one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_lots: Option<String>,
    pub not_valued: Vec<NotValuedPositionDto>,
}

/// What became of one blocked-asset arrival a sync derived or withheld
/// (`iaam-xzz5.11`).
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct BlockedArrivalDto {
    /// Present when the sync found a withdrawal paired to the redemption.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub withdrawal_operation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redemption_operation_id: Option<String>,
    /// `recorded` — the derived arrival was appended in that sync;
    /// `already_recorded` — it was already in the journal;
    /// `set_aside` — nothing was derived, and `code` says why.
    pub outcome: String,
    /// The reason code for a set-aside arrival.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// What the last sync saw and did for one instrument under the blocked flag
/// (`iaam-xzz5.11`).
///
/// Nothing here opens a broker channel: the flag is the last stored answer's,
/// the catalogue figure is the description refresh's, and each arrival's fate
/// was recorded by the sync that looked at it.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct BlockedInstrumentDto {
    pub account: Uuid,
    pub broker: String,
    pub source: String,
    pub as_of: PortfolioAsOfDto,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_on: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<String>,
    pub instrument: Uuid,
    /// Whether the instrument was in the last stored answer at all. A flag the
    /// answer never stated and a position it never listed are different
    /// findings.
    pub in_last_snapshot: bool,
    /// The broker's blocked flag as that answer stated it; absent when the
    /// answer stated none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_stated: Option<bool>,
    /// The broker's quantity in that answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity: Option<String>,
    /// The catalogue's last-write-wins blocked flag, with no time of its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalogue_blocked: Option<bool>,
    /// The catalogue handles that report it blocked.
    pub blocking_handles: Vec<String>,
    pub arrivals: Vec<BlockedArrivalDto>,
    /// The definition of the blocked/available totals this answer's sibling
    /// route publishes, so a caller reads one definition wherever it reads the
    /// figures.
    pub blocked_definition: String,
    pub available_definition: String,
}

impl BrokerSnapshotDto {
    pub(crate) fn from_domain(
        outcome: &iaam_app::scenarios::broker_snapshot::BrokerSnapshotOutcome,
    ) -> Self {
        use iaam_core::report::broker_snapshot::{AVAILABLE_DEFINITION, BLOCKED_DEFINITION};
        let positions = outcome
            .report
            .positions
            .iter()
            .map(|line| BrokerSnapshotPositionDto {
                instrument: line.instrument.inner(),
                instrument_type: line.instrument_type.clone(),
                quantity: line.quantity.0.inner().to_string(),
                quantity_lots: line
                    .quantity_lots
                    .map(|quantity| quantity.0.inner().to_string()),
                blocked: line.blocked,
                blocked_lots: line
                    .blocked_lots
                    .map(|quantity| quantity.0.inner().to_string()),
                available_quantity: line
                    .available_quantity
                    .map(|quantity| quantity.0.inner().to_string()),
                blocked_quantity: line
                    .blocked_quantity
                    .map(|quantity| quantity.0.inner().to_string()),
                current_price: line
                    .current_price
                    .as_ref()
                    .map(QuotedAmountDto::from_domain),
                accrued_coupon: line
                    .accrued_coupon
                    .as_ref()
                    .map(QuotedAmountDto::from_domain),
                value: line.value.as_ref().map(CalcMoneyDto::from_domain),
                value_withheld: line.value_withheld.map(|reason| reason.code().to_owned()),
                value_withheld_detail: line.value_withheld.map(withheld_detail),
                journal_quantity: line
                    .journal_quantity
                    .map(|quantity| quantity.0.inner().to_string()),
                difference: line
                    .difference
                    .map(|quantity| quantity.0.inner().to_string()),
            })
            .collect();
        Self {
            account: outcome.account.inner(),
            broker: outcome.broker.clone(),
            source: outcome.source.clone(),
            as_of: as_of_dto(outcome.as_of),
            observed_on: outcome.observed_on.map(|day| {
                day.format(&time::format_description::well_known::Iso8601::DATE)
                    .unwrap_or_default()
            }),
            observed_at: format_timestamp(outcome.observed_at),
            position_effective_at: match outcome.position_time {
                Some(iaam_app::ports::PortfolioPositionTime::At(at)) => format_timestamp(Some(at)),
                _ => None,
            },
            position_window: match outcome.position_time {
                Some(iaam_app::ports::PortfolioPositionTime::Window { start, end }) => {
                    format_timestamp(Some(start))
                        .zip(format_timestamp(Some(end)))
                        .map(|(start, end)| [start, end])
                }
                _ => None,
            },
            range_from: outcome
                .range_from
                .format(&time::format_description::well_known::Iso8601::DATE)
                .unwrap_or_default(),
            range_to: outcome
                .range_to
                .format(&time::format_description::well_known::Iso8601::DATE)
                .unwrap_or_default(),
            journal_as_of: outcome.journal_as_of.and_then(|day| {
                day.format(&time::format_description::well_known::Iso8601::DATE)
                    .ok()
            }),
            positions,
            comparisons: outcome
                .comparisons
                .iter()
                .map(|(instrument, check)| BrokerPositionComparisonDto {
                    instrument: instrument.inner(),
                    expected: check
                        .expected
                        .map(|quantity| quantity.0.inner().to_string()),
                    observed: check
                        .observed
                        .map(|quantity| quantity.0.inner().to_string()),
                    status: check.status.code().to_owned(),
                    reason: check.status.reason().map(str::to_owned),
                    failure: check
                        .failure
                        .as_ref()
                        .map(UnprojectedPositionDto::from_domain),
                    journal_split_remainder: check
                        .journal_split_remainder
                        .map(|quantity| quantity.0.inner().to_string()),
                })
                .collect(),
            blocked: BrokerSnapshotSideDto {
                definition: BLOCKED_DEFINITION.to_owned(),
                positions: outcome.report.blocked.positions,
                quantity: outcome.report.blocked.quantity.0.inner().to_string(),
                value: outcome
                    .report
                    .blocked
                    .value
                    .iter()
                    .map(CalcMoneyDto::from_domain)
                    .collect(),
            },
            available: BrokerSnapshotSideDto {
                definition: AVAILABLE_DEFINITION.to_owned(),
                positions: outcome.report.available.positions,
                quantity: outcome.report.available.quantity.0.inner().to_string(),
                value: outcome
                    .report
                    .available
                    .value
                    .iter()
                    .map(CalcMoneyDto::from_domain)
                    .collect(),
            },
            blocked_lots: outcome
                .report
                .blocked_lots
                .map(|quantity| quantity.0.inner().to_string()),
            not_valued: outcome
                .report
                .not_valued
                .iter()
                .map(|row| NotValuedPositionDto {
                    instrument: row.instrument.inner(),
                    reason: row.reason.code().to_owned(),
                })
                .collect(),
        }
    }
}

impl BlockedInstrumentDto {
    pub(crate) fn from_domain(
        outcome: &iaam_app::scenarios::broker_snapshot::BlockedInstrumentOutcome,
    ) -> Self {
        use iaam_core::report::broker_snapshot::{AVAILABLE_DEFINITION, BLOCKED_DEFINITION};
        Self {
            account: outcome.account.inner(),
            broker: outcome.broker.clone(),
            source: outcome.source.clone(),
            as_of: as_of_dto(outcome.as_of),
            observed_on: outcome.observed_on.map(|day| {
                day.format(&time::format_description::well_known::Iso8601::DATE)
                    .unwrap_or_default()
            }),
            observed_at: format_timestamp(outcome.observed_at),
            instrument: outcome.instrument.inner(),
            in_last_snapshot: outcome.in_last_snapshot,
            blocked_stated: outcome.blocked_stated,
            quantity: outcome
                .quantity
                .map(|quantity| quantity.0.inner().to_string()),
            catalogue_blocked: outcome.catalogue_blocked,
            blocking_handles: outcome.blocking_handles.clone(),
            arrivals: outcome
                .arrivals
                .iter()
                .map(|arrival| BlockedArrivalDto {
                    withdrawal_operation_id: arrival.withdrawal_operation_id.clone(),
                    redemption_operation_id: arrival.redemption_operation_id.clone(),
                    outcome: arrival.outcome.code().to_owned(),
                    code: arrival.code.clone(),
                    detail: arrival.detail.clone(),
                })
                .collect(),
            blocked_definition: BLOCKED_DEFINITION.to_owned(),
            available_definition: AVAILABLE_DEFINITION.to_owned(),
        }
    }
}

fn as_of_dto(as_of: iaam_app::ports::SnapshotAsOf) -> PortfolioAsOfDto {
    match as_of {
        iaam_app::ports::SnapshotAsOf::Requested => PortfolioAsOfDto::Requested,
        iaam_app::ports::SnapshotAsOf::Current => PortfolioAsOfDto::Current,
    }
}

fn withheld_detail(reason: iaam_core::report::broker_snapshot::ValueWithheld) -> String {
    use iaam_core::report::broker_snapshot::ValueWithheld;
    match reason {
        ValueWithheld::NoPrice => {
            "the broker's answer carried no current price for this position".to_owned()
        }
        ValueWithheld::InstrumentKindUnknown => {
            "this system does not know the instrument's kind, so the price's own convention \
             cannot be named"
                .to_owned()
        }
        ValueWithheld::PriceBasisNotMoneyPerUnit => {
            "the price is not money per instrument: a bond's price is a percentage of its \
             nominal and a fund's is its net asset value, and this answer carries no way to \
             turn either into a position's value"
                .to_owned()
        }
    }
}

/// What a name a document printed turned out to be.
///
/// **Three values, and the first is refused by the route** — the same shape
/// [`AccountScopeDispositionDto`] has, for the same reason. A name that *is* one
/// of the owner's accounts is said by giving an account that identifier, which
/// is what makes the statement line resolve; recording it here as a flag would
/// be a second answer to «which account is this», and the one that changes
/// nothing. So the value exists, and the route says why it will not take it,
/// rather than accepting a word it cannot honour.
///
/// `undecided` is where every printed name starts and is how a statement is
/// withdrawn. It is not «this might be his»: it is «he has not said», which is
/// the state the queue asks about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AccountNameDispositionDto {
    /// One of the owner's accounts answers to this name. Refused here: say it by
    /// giving that account the identifier its source prints.
    Mine,
    /// It is nobody's account of his — a party he paid, somebody else's account
    /// — and the records printed under it stay refused deliberately.
    NotMine,
    /// He has not said. Every name starts here, and this is the withdrawal.
    Undecided,
}

/// Recording what the owner says a printed account name is (`iaam-mk1n`).
///
/// The state this closes is one the queue could not represent: a document names
/// accounts that are not his at all, the item raised for each published only
/// `create_account`, and so the only act that closed it was one he had decided
/// against. Each such name therefore stood as required work against every report
/// he asked for.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RecordAccountNameDispositionRequest {
    /// The name as the document printed it, matched verbatim.
    ///
    /// Not an account identifier, because there is no account: this is the one
    /// string anybody here knows about the thing the document named. It is the
    /// string the queue publishes in the item and presets in this request.
    pub printed: String,
    pub disposition: AccountNameDispositionDto,
    /// Required for `not_mine` and refused for `undecided`.
    ///
    /// A name ruled out without one is indistinguishable, a year later, from a
    /// name nobody ever got round to — and the records printed under this one
    /// stay refused on the strength of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// One name a document printed, and what the owner has said it is.
///
/// **It does not say whether the name resolves.** That is a question about his
/// directory, asked wherever the name is read and against the accounts as they
/// then stand — so an account created afterwards that answers to the string
/// beats this outright and nothing here is consulted while it does. What this
/// carries is what he decided.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PrintedAccountNameDto {
    /// The name as the document printed it.
    pub printed: String,
    pub disposition: AccountNameDispositionDto,
    /// His reason, present only for `not_mine`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Whether one of the owner's products still exists.
///
/// **A second axis beside [`AccountScopeDispositionDto`], and not a fourth
/// value of it.** A scope disposition says whether an account's money belongs
/// in a report; this says whether the product is still there. A term deposit
/// that closed is `retired` and normally stays **inside** a contour, because
/// that is what keeps the interest it paid counting as an earning and the
/// movement that returned its balance internal — so a client that reached for
/// the scope route to record a closure would destroy the answer it was trying
/// to tidy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AccountRetirementStateDto {
    /// The owner has not said the product ceased. Every account starts here.
    InUse,
    /// He has said it ceased, on `effective_on`.
    Retired,
}

/// What the owner has said about whether one product still exists.
///
/// `title` and `institution` travel with `account` under the naming rule in
/// `docs/api/conventions.md` §3.
///
/// `revision` is the coordinate the whole of this axis stands at for this
/// owner, and it is the same number a report publishes as
/// `population.retirement_revision`. It is here so that a client can say which
/// state of the declarations a report it holds was computed under: a retirement
/// changes what an asset snapshot prints, and without a coordinate two runs of
/// one report over one contour version could differ with nothing to say why.
/// It advances on **every** accepted call, including a withdrawal, and never on
/// a call that changed nothing.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AccountRetirementDto {
    pub account: Uuid,
    /// What the owner calls this account.
    pub title: String,
    /// The institution he said holds it, when he said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub institution: Option<String>,
    pub state: AccountRetirementStateDto,
    /// The date the product ceased. Present exactly when `state` is `retired`.
    #[serde(
        default,
        with = "iso_date::option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<String>, format = Date)]
    pub effective_on: Option<Date>,
    pub revision: u32,
}

/// Recording, or withdrawing, that statement for one account.
///
/// The state is named rather than inferred from whether `effective_on` is
/// present, so «he ceased it» and «take that back» are two words a client
/// writes on purpose. A body carrying neither would otherwise mean a withdrawal
/// by omission, and an omission is the one thing a client makes by accident.
///
/// A date after today is refused: a product that has not ceased yet has not
/// ceased, and accepting the statement would arm a change to the asset snapshot
/// that begins on a day nobody revisits.
///
/// A second `retired` over a standing one is refused too, and the remedy is two
/// calls — withdraw, then record. Replacing the date in place would silently
/// move the boundary under every snapshot already taken between the two dates,
/// which is the retroactivity the revision exists to make visible.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RecordAccountRetirementRequest {
    /// The statement being recorded, or taken back: `retired` or `in_use`.
    ///
    /// **What an accepted `retired` changes is bounded, and the bound is the
    /// point of the operation.** From `effective_on` the asset snapshot stops
    /// publishing the account's row and its membership of its cash class — but
    /// only where every one of that row's figures is zero — and
    /// `population.retirement_revision` advances. That is the whole of it.
    ///
    /// **No figure moves.** No classification changes, ever. A snapshot taken
    /// while the product was still open is untouched. The balances answer keeps
    /// the account's row, because that answer is what the journal holds per
    /// account and is what a statement is reconciled against. Nothing hides a
    /// retired account from the account list or from the outstanding-work
    /// queue, and where a retired row's figures are not all zero the row stands
    /// with `retired_account_not_empty` beside it — a retirement never hides
    /// money.
    ///
    /// So which of the owner's products still exist is read off any report's
    /// `population`, keeping the entries with no `retirement`, and it is read
    /// out to him by their `title` and `institution` rather than by the
    /// identifiers beside them. It is never read off the contour's
    /// composition, which answers whose money is in the figures and not whether
    /// the product is still there.
    pub state: AccountRetirementStateDto,
    /// Required for `retired` and refused for `in_use`.
    #[serde(
        default,
        with = "iso_date::option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<String>, format = Date)]
    pub effective_on: Option<Date>,
}

/// The owner's, or an agent's, statement that an account should never have
/// existed (`iaam-o0oj`).
///
/// **A third axis, not a spelling of the two above it.** A retirement says a
/// product existed and ended; a scope disposition says a product exists and
/// the owner's reports leave it out. This says there was never an account
/// here at all — see `iaam_core::retraction`'s own doc comment for the
/// distinction and why blurring it is exactly the mistake `iaam-o0oj` found.
///
/// `title` and `institution` travel with `account` under
/// `docs/api/conventions.md` §3, the same as every other account route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AccountRetractionDto {
    pub account: Uuid,
    /// What the owner calls this account.
    pub title: String,
    /// The institution he said holds it, when he said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub institution: Option<String>,
    pub retracted: bool,
}

/// Record, or withdraw, that statement for one account.
///
/// Refused when the account carries a business fact: you cannot un-exist a
/// thing money moved through. Refused too when a caller other than the owner
/// did not declare the account itself — the owner may always retract, and an
/// agent may retract only what it created (`iaam-7ffl`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema)]
pub struct RecordAccountRetractionRequest {
    /// `true` to record the statement, `false` to withdraw it.
    pub retracted: bool,
}

/// The owner's statement about which of his accounts money moves between.
///
/// `stated` is the field that carries the third state. An empty `partners` list
/// means two different things — «none of my others» and «he has not said» — and
/// a response that spelled both as `[]` would let a caller read a silence as an
/// answer.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AccountTransferPartnersDto {
    pub account: Uuid,
    /// Whether the owner has ruled at all.
    pub stated: bool,
    /// The accounts he named. Empty while `stated` is false, and legitimately
    /// empty when he has stated that none of his others is on the other side.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub partners: Vec<Uuid>,
}

/// Recording that statement for one account.
///
/// An empty list is accepted and is not the same as not calling the route: it
/// is «money moves between this account and none of my others», and it is what
/// closes the queue item for an account that genuinely stands alone.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RecordAccountTransferPartnersRequest {
    pub partners: Vec<Uuid>,
}

/// One account's statement inside a batch.
///
/// The account moves from the path into the body, and nothing else changes: the
/// list is still «these, and no others», still about this one account, and
/// still says nothing about whether an account it names moves money with a
/// third. That is why the batch carries one entry per account rather than a set
/// of pairs — the relation is not what is being recorded, the closure is, and a
/// closure is a fact about exactly one account.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AccountTransferPartnersStatementDto {
    pub account: Uuid,
    /// Legitimately empty: «money moves between this account and none of my
    /// others», the answer that closes the queue item for an account that
    /// stands alone.
    #[serde(default)]
    pub partners: Vec<Uuid>,
}

/// Recording those statements for several accounts in one call.
///
/// The queue asks the question once per account and twelve accounts were twelve
/// round trips. This collapses the round trips and nothing else: every check the
/// single-account route makes is made here, per entry, and the whole batch is
/// refused if any entry fails one.
///
/// An account may appear at most once. Two enumerations for one account cannot
/// both be the complete one, and picking the later would silently discard a
/// statement the owner made.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RecordAccountTransferPartnersBatchRequest {
    pub statements: Vec<AccountTransferPartnersStatementDto>,
}

/// The statements as they stand after the batch, read back in the order asked.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AccountTransferPartnersBatchDto {
    pub statements: Vec<AccountTransferPartnersDto>,
}

/// Account creation.
///
/// Every field but `title` is optional, and a request that omits them all is
/// exactly the request this endpoint accepted before they existed.
///
/// Sending `provider` and `provider_account_id` makes the call an upsert by
/// external identity: a create repeating an identity already recorded returns
/// the account created last time, with `200 OK`, rather than minting a second
/// one. The pair travels together — one half alone is refused, because a request
/// that stated half an identity would be stored as having stated none and the
/// caller would discover it only on the re-import that duplicated the account.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateAccountRequest {
    /// The owner's own name for the account: what he calls it and what every
    /// report and list prints back to him.
    ///
    /// **The one field here a person fills in, and it was the only one with no
    /// description at all.** Every field below carries one because the machinery
    /// needs explaining; this one carried none because it seemed obvious, and an
    /// agent putting the question to the owner built it out of the nearest prose
    /// there was — the paragraph about `provider_account_id` — and asked him
    /// about printed identifiers instead of about the name he will read.
    ///
    /// It is not an identifier and nothing is scoped by it. It does take part in
    /// resolving which account a statement line names, and only where nothing
    /// better does: `provider_account_id` is matched first, so an account
    /// carrying one is found by that and a rename costs nothing, while an
    /// account carrying none is found by this and a rename can stop a statement
    /// resolving. A client putting this question to the owner says that much —
    /// the queue's own wording for it is in `MissingInputDto.prompt`.
    ///
    /// **It is his to give and never a client's to guess.** Where a document
    /// names an account this instance holds none for, the answer is to ask him,
    /// or to send the string the source printed as `provider_account_id` below.
    /// Inventing a plausible name does not make the refused records import: it
    /// makes a second account he never asked for, which he then has to find and
    /// retire.
    pub title: String,
    /// The institution the account is held at, as the owner names it.
    ///
    /// Free text this system does not interpret, and distinct from `provider`
    /// below: this is the bank, and `provider` is a label scoping the
    /// identifiers some client derived. A person can answer this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub institution: Option<String>,
    /// The client's own label for the source. iaam does not interpret it; it
    /// scopes the identifier below so that two sources printing short
    /// sequential identifiers cannot collide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Whatever the source prints for this account. iaam accepts any string and
    /// stores it as given: it does not require a fingerprint and does not
    /// compute one. Client tooling is advised to send a stable derived value
    /// rather than the printed number, and to change `provider` whenever it
    /// changes that derivation — a re-derivation must present as a new source
    /// rather than as new accounts.
    ///
    /// **The string a statement printed for the account belongs here, and not
    /// in the title.** A document names each account in its institution's own
    /// words, and a name this instance holds no account for refuses every
    /// record on it; an account carrying that string as its printed identity
    /// resolves those records the next time the same document is read. The same
    /// string put in the title instead leaves the owner with a name he did not
    /// choose, and the rename he is entitled to make then stops the document
    /// resolving.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_account_id: Option<String>,
    /// What kind of cash the account holds, where the owner has said.
    ///
    /// Optional, and absent means he has not said. It is read by the asset
    /// snapshot, which groups cash by class; nothing about importing depends on
    /// it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cash_class: Option<CashAssetClassDto>,
    /// What a negative balance on this account would mean. Optional, and
    /// defaulting to no statement at all. It is the owner's, never inferred,
    /// and never read off `cash_class`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub negative_balance_expectation: Option<NegativeBalanceExpectationDto>,
    /// Further identifiers this account is reached by, each in a namespace.
    ///
    /// Not a second spelling of `provider_account_id`, which is the identity one
    /// source prints and takes part in the upsert above. These are additional
    /// handles — a card, a contract number — and they are replaced as a whole
    /// set by their own route rather than merged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<AccountAliasDto>,
}

/// One account result in a per-element account batch.
///
/// Account setup rows are independent statements about independent accounts.
/// A malformed or refused row is reported here and does not roll back rows that
/// were already applied; the owner can therefore correct one account without
/// repeating the other eleven. `outcome` is `created`, `existing`, `applied` or
/// `rejected`, and exactly one of `account`, `declarations` and `error` is set
/// according to that outcome.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AccountBatchResultDto {
    /// One-based position in the request batch.
    pub row: usize,
    /// `created`, `existing`, `applied` or `rejected`.
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<AccountDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declarations: Option<AccountDeclarationsDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ApiError>,
}

impl AccountBatchResultDto {
    #[must_use]
    pub fn accepted(row: usize, outcome: &str, account: AccountDto) -> Self {
        Self {
            row,
            outcome: outcome.to_owned(),
            account: Some(account),
            declarations: None,
            error: None,
        }
    }

    #[must_use]
    pub fn declarations(row: usize, value: AccountDeclarationsDto) -> Self {
        Self {
            row,
            outcome: "applied".to_owned(),
            account: None,
            declarations: Some(value),
            error: None,
        }
    }

    #[must_use]
    pub fn rejected(row: usize, error: ApiError) -> Self {
        Self {
            row,
            outcome: "rejected".to_owned(),
            account: None,
            declarations: None,
            error: Some(error),
        }
    }
}

/// Several account creation requests, answered one row at a time.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateAccountsBatchRequest {
    pub accounts: Vec<CreateAccountRequest>,
}

/// One account's alias replacement inside a batch.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct ReplaceAccountAliasesBatchItem {
    pub account: Uuid,
    #[serde(flatten)]
    pub request: ReplaceAccountAliasesRequest,
}

/// Several account alias replacements, answered one row at a time.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct ReplaceAccountAliasesBatchRequest {
    pub accounts: Vec<ReplaceAccountAliasesBatchItem>,
}

/// One account title replacement inside a batch.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct RenameAccountBatchItem {
    pub account: Uuid,
    #[serde(flatten)]
    pub request: RenameAccountRequest,
}

/// Several account title replacements, answered one row at a time.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct RenameAccountsBatchRequest {
    pub accounts: Vec<RenameAccountBatchItem>,
}

/// One account declaration replacement inside a batch.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct ReplaceAccountDeclarationsBatchItem {
    pub account: Uuid,
    #[serde(flatten)]
    pub request: ReplaceAccountDeclarationsRequest,
}

/// Several account declaration replacements, answered one row at a time.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct ReplaceAccountDeclarationsBatchRequest {
    pub accounts: Vec<ReplaceAccountDeclarationsBatchItem>,
}

/// The aliases an account carries, as the owner now states them.
///
/// The whole set, not a change to it. An empty list is a real statement —
/// "this account is reached by no further identifier" — and it is how the last
/// alias is withdrawn.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ReplaceAccountAliasesRequest {
    pub aliases: Vec<AccountAliasDto>,
}

/// What the owner calls an account, as he now calls it.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RenameAccountRequest {
    /// The new title. Trimmed, and refused when nothing is left of it.
    ///
    /// It replaces the old one rather than joining it: a title is the last tier
    /// an account name resolves through, so the previous name stops reaching
    /// this account. That is deliberate — a name is changed because it was
    /// wrong. To keep the old one reaching it, state it as an alias.
    pub title: String,
}

/// The declarations an account carries beside its title, as the owner now
/// states them.
///
/// Every field is optional, and **absent means «leave this one alone»**. That is
/// the third state, and it is the reason each present field is an object with a
/// `stated` flag rather than a bare value: a request shape where absence meant
/// «none» would withdraw, on every call, every declaration the caller did not
/// happen to repeat — and one of these decides which account a later import
/// lands on.
///
/// `AccountTransferPartnersDto` carries the same `stated` flag for the same
/// reason one noun away. So the three states of one field read:
///
/// - the key is absent — he has not mentioned it, and nothing changes;
/// - `{"stated": false}` — he states none, and the stored value is cleared;
/// - `{"stated": true, ...}` — he states this.
///
/// Aliases are not here. They are a set replaced whole, and
/// [`ReplaceAccountAliasesRequest`] is their route.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ReplaceAccountDeclarationsRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<AccountIdentityStatementDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cash_class: Option<AccountCashClassStatementDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub negative_balance_expectation: Option<AccountNegativeBalanceExpectationStatementDto>,
}

/// The owner's statement about the identity a source prints for this account.
///
/// The pair travels together, and a statement carrying one half is refused for
/// the reason account creation refuses one: an identifier without the source
/// that printed it has no scope, and a source without an identifier names no
/// account. Both halves are absent exactly when `stated` is false.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AccountIdentityStatementDto {
    /// Whether the account has an external identity at all. `false` withdraws
    /// the one it carried, and is not the same call as omitting `identity`.
    pub stated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Opaque, exactly as at creation: iaam does not parse it, does not check
    /// its shape, and never renders it where a title belongs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_account_id: Option<String>,
}

/// The owner's statement about the class of cash this account holds.
///
/// A grouping label read by one report heading and by nothing else (decision
/// 0004 §3). Changing it is safe by construction — no rule consults it — so it
/// needs no ceremony beyond his word, and the route asks for none.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AccountCashClassStatementDto {
    /// Whether he states a class at all. `false` returns the account to «not
    /// stated», which groups under its own heading and is never guessed.
    pub stated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<CashAssetClassDto>,
}

/// The owner's statement about what a negative balance on this account means.
///
/// A warning and never a constraint (`iaam-d41s`): the only thing that reads it
/// sets `contradicts_expectation` beside a figure the report states either way.
/// Changing it therefore invalidates nothing already recorded, and the route
/// asks no more than it asks for a class.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AccountNegativeBalanceExpectationStatementDto {
    /// Whether he has said anything about a minus here. `false` returns the
    /// account to «he has not said», which is never filled in by inference.
    pub stated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expectation: Option<NegativeBalanceExpectationDto>,
}

/// The account as its declarations now stand, with what the call did not do.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AccountDeclarationsDto {
    pub account: AccountDto,
    /// Present exactly when the call displaced an identity the account was
    /// already carrying — replaced it with another, or withdrew it.
    ///
    /// Absent for the three cases that are ordinary: the account carried no
    /// identity, the call did not mention the identity, or the identity stated
    /// is the one already recorded. Giving an identity to an account that had
    /// none is a first statement and needs no announcement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_repointed: Option<AccountIdentityRepointedDto>,
}

/// An identity was re-pointed, and here is what that did not do.
///
/// **The change is recorded rather than refused, and this block is why that is
/// safe to publish rather than a thing to hide.** The refusal one reaches for
/// first — «facts were imported under the old identity, so refuse» — cannot be
/// stated against this journal. An event records the account it belongs to and a
/// free `source` label; no column and no event kind records the external
/// identity in force when the row arrived, and the journal is append-only in the
/// database, so nothing can be backfilled to make one. A refusal would have to
/// be conditioned instead on «this account has facts at all», which refuses an
/// account whose whole history was typed in by hand under no identity, and still
/// does not answer the question anyone asked.
///
/// So the owner is told what happened and what did not, and he decides.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AccountIdentityRepointedDto {
    /// The identity the account answered to until this call.
    ///
    /// Returned rather than withheld, for the same reason what a source prints
    /// is stored at all: a mismatched import is debuggable by reading the value,
    /// and an owner who has just re-pointed an account needs to see which
    /// identity he displaced.
    pub previous: AccountIdentityStatedDto,
    /// Whether the journal holds any business fact recorded against this
    /// account.
    ///
    /// About the **account**, not about the identity — the journal cannot answer
    /// the second question, and this field is deliberately not named as though
    /// it could. `true` is the case worth reading twice: those facts stayed
    /// where they were.
    pub facts_recorded: bool,
    /// The specific things this call did not do. A closed set, and each `detail`
    /// is a constant of its `kind` with nothing interpolated into it.
    pub not_done: Vec<AccountIdentityNotDoneDto>,
}

/// Both halves of an identity, as a value rather than a statement.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AccountIdentityStatedDto {
    pub provider: String,
    pub provider_account_id: String,
}

/// One thing re-pointing an identity did not do.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AccountIdentityNotDoneDto {
    /// Which of them: `facts_not_moved`, `previous_identity_not_reserved` or
    /// `no_fact_records_the_identity_it_arrived_under`.
    pub kind: String,
    /// What that means, in one sentence, constant for the kind.
    pub detail: String,
}

/// Broker environment in the transport layer. A separate type because
/// the port's `BrokerEnvironment` knows nothing about OpenAPI and should not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BrokerEnvironmentDto {
    Prod,
    Sandbox,
}

impl BrokerEnvironmentDto {
    #[must_use]
    pub const fn to_domain(self) -> BrokerEnvironment {
        match self {
            Self::Prod => BrokerEnvironment::Prod,
            Self::Sandbox => BrokerEnvironment::Sandbox,
        }
    }
}

/// Configured broker access.
///
/// `Debug` is derived: there is no secret in this type — neither the token nor
/// the ciphertext reaches it, because neither exists in the port.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct BrokerAccessDto {
    pub id: Uuid,
    pub broker: String,
    /// Environment: `prod` or `sandbox`. A string rather than an enum:
    /// the record came from the database, and an unfamiliar value must reach
    /// the owner as-is rather than be turned into a read failure.
    pub environment: String,
    /// Permission scope. Always `read_only`: trading permissions are not
    /// are not requested under any circumstances (§14).
    pub scope: String,
    pub created_at: String,
    /// Revocation time. `null` — access is active. The field is not omitted
    /// when there is no value: an omitted field is indistinguishable from «unknown».
    pub revoked_at: Option<String>,
}

impl BrokerAccessDto {
    #[must_use]
    pub fn from_domain(access: BrokerAccessView) -> Self {
        Self {
            id: access.id,
            broker: access.broker,
            environment: access.environment,
            scope: access.scope,
            created_at: access.created_at,
            revoked_at: access.revoked_at,
        }
    }
}

/// Permission scope in the transport layer. A separate type because the application's `Scope`
/// knows nothing about OpenAPI and should not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TokenScopeDto {
    /// Full owner access. It is **not accepted** in an issuance request:
    /// the owner is created with `iaam claim --label <label>`.
    Owner,
    Agent,
    ReadOnly,
}

impl TokenScopeDto {
    #[must_use]
    pub const fn from_domain(scope: Scope) -> Self {
        match scope {
            Scope::Owner => Self::Owner,
            Scope::Agent => Self::Agent,
            Scope::ReadOnly => Self::ReadOnly,
        }
    }
}

/// Token issuance request.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateTokenRequest {
    /// What this token will be used by: «home agent», «phone».
    /// The label is the only means of later identifying which token to revoke.
    pub label: String,
    pub scope: TokenScopeDto,
}

/// Newly issued token.
///
/// The token is returned and shown **once**; only its hash remains in the
/// database, so it cannot be shown again.
#[derive(Clone, Serialize, ToSchema)]
pub struct IssuedTokenDto {
    /// Record identifier — used to revoke the token.
    pub id: Uuid,
    /// The token itself. Shown **once**: only
    /// its hash remains in the database, so it cannot be displayed again.
    #[schema(format = Password, example = "<secret>")]
    pub token: String,
    pub label: String,
    pub scope: TokenScopeDto,
}

/// Custom `Debug`: derived output would write the token to the very first log,
/// and the log outlives both the process and the token itself.
impl fmt::Debug for IssuedTokenDto {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("IssuedTokenDto")
            .field("id", &self.id)
            .field("token", &"<redacted>")
            .field("label", &self.label)
            .field("scope", &self.scope)
            .finish()
    }
}

impl IssuedTokenDto {
    #[must_use]
    pub fn from_domain(issued: IssuedToken) -> Self {
        Self {
            id: issued.id,
            token: issued.token,
            label: issued.label,
            scope: TokenScopeDto::from_domain(issued.scope),
        }
    }
}

/// Issued token in a list.
///
/// Derived `Debug`: this type contains no secret — neither the token nor its hash
/// gets here, because neither is present in the port.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct TokenDto {
    pub id: Uuid,
    pub label: String,
    pub scope: TokenScopeDto,
    pub created_at: String,
    /// Revocation time. `null` — the token is active. The field is not omitted
    /// when there is no value: an omitted field is indistinguishable from «unknown».
    pub revoked_at: Option<String>,
}

impl TokenDto {
    #[must_use]
    pub fn from_domain(token: TokenView) -> Self {
        Self {
            id: token.id,
            label: token.label,
            scope: TokenScopeDto::from_domain(token.scope),
            created_at: token.created_at,
            revoked_at: token.revoked_at,
        }
    }
}

/// Creating a perimeter.
///
/// This request creates a contour and does nothing else. Adding a version to a
/// contour that exists is `POST /v1/contours/{contour}/versions`, which names
/// the contour in its path.
///
/// The two were one route, whose `contour` field was optional and whose absence
/// meant «mint a fresh perimeter». An agent that had already drawn one called it
/// again to bring a second bank inside and was given a second contour holding
/// that bank alone — every operation recorded, every verdict positive, and the
/// report over the newer contour showing one bank.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateContourVersionRequest {
    /// Not accepted. A request naming a contour is refused with `422` rather
    /// than honoured or ignored: honouring it is the defect, and ignoring it
    /// would leave every client already sending the field creating perimeters it
    /// did not ask for. Use `POST /v1/contours/{contour}/versions`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contour: Option<Uuid>,
    pub title: String,
    pub accounts: Vec<Uuid>,
}

/// Adding a version to a contour that already exists.
///
/// The contour is named by the path, so there is no field whose absence could be
/// read as «make me a new one».
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AddContourVersionRequest {
    /// The complete composition the contour is to have from this version.
    ///
    /// A version is a whole membership list, not a delta: sending only the
    /// account being added would drop every existing member.
    pub accounts: Vec<Uuid>,
    /// The title for the new version. Absent — the title the contour already
    /// carries is kept, so the owner is never asked to retype a name he has
    /// already given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The version the caller believes is current. Absent — no precondition is
    /// checked.
    ///
    /// A composition is written whole, so a caller that read version 1, decided
    /// on a composition and sent it after someone else wrote version 2 does not
    /// merge with that writer — it silently discards them. Stating the version
    /// it reasoned from turns that into a `409`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_version: Option<u32>,
}

/// Perimeter version response.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ContourVersionDto {
    pub contour: Uuid,
    pub version: u32,
    /// The title the version carries.
    pub title: String,
    pub accounts: Vec<Uuid>,
    /// Whether this call brought the contour into existence.
    ///
    /// The field the split makes necessary: a caller must be able to tell «I
    /// created the perimeter» from «the perimeter was already there and I wrote
    /// into it», and could not, because both answers looked identical.
    pub created: bool,
}

/// A contour at its current version, with the composition that version names.
///
/// The read side of the same composition the write routes build, derived from
/// it rather than stored beside it: an import skill has to be able to check the
/// perimeter it was handed against what the system believes, and a second copy
/// would be a second thing to keep in step.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ContourDto {
    pub contour: Uuid,
    pub title: String,
    /// The current version. Every earlier one is still in the store; this is the
    /// one a report uses when no version is asked for.
    pub version: u32,
    /// The accounts this version covers. Empty is a real answer: a version can
    /// be recorded with no members, and it covers nothing.
    /// **This is the set the owner considers his portfolio, and the boundary is
    /// his rather than an institution's.** Accounts at one bank sit on one side
    /// of it only because he put them there, and two of his products at the
    /// same bank may fall on opposite sides.
    ///
    /// Two consequences hold over every figure computed against this version.
    /// Money moved between two accounts named here changes no return — it is
    /// one of his pockets into another, not money he put in or took out. Money
    /// arriving from an account not named here is a **contribution**, and money
    /// leaving to one is a withdrawal.
    pub accounts: Vec<Uuid>,
    /// Other current contours with the same title. These are unrelated
    /// perimeters, not a version of this contour; `version` is not a relation
    /// between them. The identifier is the only thing that distinguishes what
    /// a report answers about; use these identifiers to compare compositions
    /// or reports.
    pub same_title_contours: Vec<Uuid>,
}

/// The owner's contours, and which of them his reports are about.
///
/// **An object, not the bare array this route used to answer with.** «No
/// contour is declared» is a fact about the whole list that no item in it can
/// carry, and an empty list has to be able to say it as plainly as a populated
/// one — the same reason `GET /v1/actions` is a wrapper (§1.4a).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ContourListDto {
    /// Every contour the owner holds, each at its current version, in the order
    /// the identifiers sort.
    pub contours: Vec<ContourDto>,
    /// The contour the owner's reports are about, or `null` when he has
    /// declared none.
    ///
    /// **A caller reads it and names it; nothing resolves it for him.** A
    /// report request still carries the contour it is about, and a request that
    /// omits one is refused exactly as it was before this field existed: no
    /// report reads this declaration and no route substitutes it for a missing
    /// parameter. What it removes is the guess — a caller facing two contours
    /// with one title reads this and knows which to name.
    ///
    /// **Undeclared is published rather than omitted.** The field is present and
    /// `null`; it is never absent, because an absent field cannot be told from
    /// one a client does not know how to read.
    ///
    /// **The identifier and nothing copied beside it.** No title travels here,
    /// and no item carries a flag saying it is the declaration: the name of
    /// this contour is the `title` of its own item in `contours`, and a second
    /// copy of it, or a second way of saying which contour is the default, is a
    /// second thing that can come to disagree with the first.
    ///
    /// **It follows the contour, not a version of it.** A report taken over the
    /// contour this field names is computed over whatever composition that
    /// contour stands at when the report is asked for, which is what lets the
    /// owner widen the perimeter without restating the declaration. It says
    /// nothing about a report the caller asked about another contour, about
    /// reconciliation (which takes an account), about the membership of the
    /// perimeter, or that successive reports are comparable: a caller who needs
    /// two reports to be comparable keeps the `(contour, version)` pair each
    /// answer publishes.
    pub default_contour: Option<Uuid>,
}

/// Which contour the owner's reports are about.
///
/// The contour is named here rather than in the path, so that declaring one and
/// reading one back are two different routes rather than two readings of one
/// path, and so that no literal segment sits beside `/v1/contours/{contour}`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DeclareReportDefaultContourRequest {
    /// The contour, by identifier. It must be one the caller holds, and it must
    /// have a composition: a perimeter covering no account is not a useful
    /// subject for a report request.
    pub contour: Uuid,
}

/// Exchange rate for a date specified by the owner (§6.1).
///
/// The pair is spelled `base`/`quote`, as it is in the `market/fx` query and in
/// the rows that route answers: `from` and `to` are the interval on every other
/// route, and one name per thing is worth more than a shorter name here.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct FxRateDto {
    /// The currency being priced — the `USD` of `USD/RUB`.
    pub base: CurrencyDto,
    /// The currency it is priced in — the `RUB` of `USD/RUB`.
    pub quote: CurrencyDto,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub date: Date,
    pub rate: String,
}

/// A price series: its rows and the boundary the data is complete through.
///
/// The boundary is a property of the answer rather than of a row — it is one
/// value for the whole series — and it is returned even when `rows` is empty.
/// That is the only way a client can tell "this instance holds nothing for the
/// series" (`complete_through` is `null`) from "the series is complete and
/// holds no value in this interval".
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct MarketPriceSeriesDto {
    /// One priced observation per row: the requested instrument on one date,
    /// with the provenance behind that value.
    pub rows: Vec<MarketPriceDto>,
    /// The date the series is known to be complete through, or `null` when this
    /// instance has published nothing for the series at all. Always present:
    /// an answer that omitted it would say nothing about how far the data goes.
    #[serde(with = "iso_date::option")]
    #[schema(value_type = Option<String>, format = Date, required = true)]
    pub complete_through: Option<Date>,
}

/// An exchange-rate series: its rows and the boundary the data is complete
/// through. Same shape and same reading as [`MarketPriceSeriesDto`].
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct MarketFxSeriesDto {
    /// One exchange-rate observation per row, for the requested pair on one
    /// date, with the provenance behind that value.
    pub rows: Vec<MarketFxDto>,
    /// The date the series is known to be complete through, or `null` when this
    /// instance has published nothing for the series at all. Always present:
    /// an answer that omitted it would say nothing about how far the data goes.
    #[serde(with = "iso_date::option")]
    #[schema(value_type = Option<String>, format = Date, required = true)]
    pub complete_through: Option<Date>,
}

/// A key-rate series: its intervals and the boundary the data is complete
/// through. Same shape and same reading as [`MarketPriceSeriesDto`].
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct MarketKeyRateSeriesDto {
    /// One interval per row: a rate that held from one date to the next, as
    /// derived from daily observations.
    pub rows: Vec<MarketKeyRateDto>,
    /// The date the series is known to be complete through, or `null` when this
    /// instance has published nothing for the series at all. Always present:
    /// an answer that omitted it would say nothing about how far the data goes.
    #[serde(with = "iso_date::option")]
    #[schema(value_type = Option<String>, format = Date, required = true)]
    pub complete_through: Option<Date>,
}

/// Price observation with full provenance.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct MarketPriceDto {
    pub instrument: Uuid,
    pub board: String,
    pub session: i64,
    pub kind: String,
    pub value: String,
    pub currency: String,
    /// The basis in force for this row: whether the value is money per unit,
    /// a percentage of the remaining face, or `unknown` — the source never
    /// established one, and the price is then not converted into money at all.
    ///
    /// **Three statements about the basis, and their agreement is not a
    /// given.** This field is the basis in force; `recorded_quotation_basis` is
    /// what the source recorded, as it recorded it; `quotation_basis_status` is
    /// how well that basis is proven. Where they diverge — and a
    /// `quotation_basis_status` of `contradicts` says they do — the source
    /// contradicts itself about its own price, and the row publishes that
    /// rather than settling it. All three are read before the value is quoted;
    /// none of them stands for the other two.
    #[serde(default)]
    pub quotation_basis: QuotationBasisDto,
    /// The basis exactly as it stands in the source's own record, before
    /// anything was checked against it.
    ///
    /// It is not the basis to compute with — `quotation_basis` is. Where the
    /// evidence the source publishes beside this record disagrees with it,
    /// the basis in force falls to `unknown` while this field goes on reading
    /// what was recorded, so that a reader sees the source contradicting
    /// itself instead of one value quietly corrected into another.
    pub recorded_quotation_basis: String,
    /// How well the basis in force is proven: `proven` — the source's own
    /// evidence confirms the record; `contradicts` — that evidence says
    /// something else; `not_proven` — there is no evidence either way.
    ///
    /// The last two are not one state worn twice. `contradicts` is a defect
    /// in the source and `not_proven` a record that was never complete, and
    /// they lead to different work. Under either, `quotation_basis` reads
    /// `unknown` and the price is not converted into money; this field is the
    /// only one that says which of the two put it there.
    pub quotation_basis_status: QuotationBasisStatusDto,
    #[serde(default)]
    pub basis_evidence: Option<String>,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub date: Date,
    pub source: String,
    pub observed_at: String,
    pub quality: String,
}

/// Exchange-rate observation with full provenance.
///
/// The pair is spelled as the query spells it, `base`/`quote`: a client that
/// asked for `base=USD&quote=RUB` reads the same two names back.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct MarketFxDto {
    /// The currency being priced — the `USD` of `USD/RUB`.
    pub base: CurrencyDto,
    /// The currency it is priced in — the `RUB` of `USD/RUB`.
    pub quote: CurrencyDto,
    pub nominal: u32,
    pub value: String,
    pub unit_rate: String,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub date: Date,
    pub source: String,
    pub observed_at: String,
    pub quality: String,
}

/// Key rate interval derived from daily observations.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct MarketKeyRateDto {
    pub value: String,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub from: Date,
    #[serde(with = "iso_date::option")]
    #[schema(value_type = Option<String>, format = Date)]
    pub until: Option<Date>,
    pub source: String,
    pub observed_at: String,
    pub quality: String,
    /// How the interval's left boundary — the `from` date — was arrived at.
    ///
    /// `observed` — the rate was seen on that day.
    /// `inferred_across_non_trading_days` — the source publishes trading days
    /// only, and the day the rate took effect falls somewhere between the last
    /// day it was seen at the old value and the first day it was seen at this
    /// one.
    ///
    /// An inferred boundary is this instance reading a gap in the source, not a
    /// date the source stated, so it is quoted as the start of the interval and
    /// never as the day the rate was changed. The value itself and the
    /// right-hand end are observed either way.
    pub boundary: String,
}

/// Service status.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct HealthDto {
    pub status: String,
    pub projection_version: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use iaam_core::event::provenance::{ParserVersion, RawHash};
    use iaam_core::ids::{EventId, InstrumentId};
    use iaam_core::numeric::xirr::SolverRefusal;
    use iaam_core::reconciliation::evidence::{Evidence, Ground, SourceChannel};

    #[test]
    fn a_cross_currency_disposal_says_which_of_the_two_it_is() {
        // The sentence is the only thing the owner reads about this gap: it
        // must say that the realised result is missing and that the quantity
        // and the cash are not.
        let text = issue(&MaterialIssue::CrossCurrencyProceeds {
            account: iaam_core::ids::AccountId::new_random(),
            instrument: iaam_core::ids::InstrumentId::new_random(),
        });
        assert!(text.contains("paid out in a currency other than the cost basis"));
        assert!(text.contains("the realised result is not computed"));
        assert!(text.contains("the quantity and the cash are"));
    }

    fn amount(value: &str) -> AmountDto {
        AmountDto {
            amount: value.to_owned(),
            currency: CurrencyDto::Rub,
        }
    }

    /// The variant name in JSON is part of the contract: the external agent
    /// uses it to choose how to parse the value. The `match` is exhaustive, so a new variant
    /// must break the build rather than silently appear unnamed (§15.1).
    fn corporate_action_tag(action: &CorporateActionDto) -> &'static str {
        match action {
            CorporateActionDto::PartialRedemption { .. } => "partial_redemption",
            CorporateActionDto::Redemption { .. } => "redemption",
            CorporateActionDto::Conversion { .. } => "conversion",
        }
    }

    fn offer_tag(action: &OfferExerciseDto) -> &'static str {
        match action {
            OfferExerciseDto::Submitted { .. } => "submitted",
            OfferExerciseDto::Cancelled { .. } => "cancelled",
            OfferExerciseDto::Settled { .. } => "settled",
        }
    }

    #[test]
    fn redemption_without_custody_is_not_given_an_invented_place() {
        let dto = CorporateActionDto::Redemption {
            instrument: Uuid::new_v4(),
            custody: None,
            quantity: "10".into(),
            principal_returned_per_unit: Some(amount("1000")),
            posted_principal: None,
            compensation: amount("10000.00"),
            effective_date: time::macros::date!(2026 - 06 - 01),
            record_date: None,
            grounds: None,
        };
        let json = serde_json::to_value(&dto).unwrap();
        let restored: CorporateActionDto = serde_json::from_value(json).unwrap();
        let CorporateAction::Redemption { custody, .. } = restored.to_domain().unwrap() else {
            panic!("expected redemption");
        };
        assert_eq!(custody, None);
    }

    #[test]
    fn posted_redemption_keeps_one_ruble_for_three_securities() {
        let make = |per_unit, posted| CorporateActionDto::Redemption {
            instrument: Uuid::new_v4(),
            custody: None,
            quantity: "3".into(),
            principal_returned_per_unit: per_unit,
            posted_principal: posted,
            compensation: amount("1"),
            effective_date: time::macros::date!(2026 - 06 - 01),
            record_date: None,
            grounds: None,
        };
        let dto = make(None, Some(amount("1")));
        let json = serde_json::to_value(&dto).unwrap();
        assert!(json.get("principal_returned_per_unit").is_none());
        let restored: CorporateActionDto = serde_json::from_value(json).unwrap();
        let CorporateAction::Redemption {
            principal_returned_per_unit,
            ..
        } = restored.to_domain().unwrap()
        else {
            panic!("expected redemption");
        };
        let iaam_core::money::ReturnedPrincipal::Posted(principal) = principal_returned_per_unit
        else {
            panic!("expected posted principal, not a rounded per-unit amount");
        };
        assert_eq!(principal.amount().raw(), 100);
        assert!(make(None, None).to_domain().is_err());
        assert!(
            make(Some(amount("1")), Some(amount("1")))
                .to_domain()
                .is_err()
        );
    }

    #[test]
    fn every_corporate_action_member_names_itself_in_json() {
        let redemption_fields = || CorporateActionDto::Redemption {
            instrument: Uuid::new_v4(),
            custody: Some(Uuid::new_v4()),
            quantity: "10".into(),
            principal_returned_per_unit: Some(amount("1000")),
            posted_principal: None,
            compensation: amount("10000.00"),
            effective_date: time::macros::date!(2026 - 06 - 01),
            record_date: None,
            grounds: None,
        };
        let members = [
            CorporateActionDto::PartialRedemption {
                instrument: Uuid::new_v4(),
                custody: Some(Uuid::new_v4()),
                quantity: "10".into(),
                principal_returned_per_unit: amount("100"),
                compensation: amount("1000.00"),
                effective_date: time::macros::date!(2026 - 05 - 20),
                record_date: Some(time::macros::date!(2026 - 05 - 18)),
                grounds: None,
            },
            redemption_fields(),
            CorporateActionDto::Conversion {
                predecessor: Uuid::new_v4(),
                successor: Uuid::new_v4(),
                custody: Uuid::new_v4(),
                ratio: "1".into(),
                quantity_in: "10".into(),
                quantity_out: "10".into(),
                fractional: FractionalTreatmentDto::NotApplicable,
                compensation: None,
                effective_date: time::macros::date!(2026 - 07 - 01),
                record_date: None,
                grounds: None,
                basis_transfer: BasisTransferRuleDto::CarryOver,
            },
        ];
        for member in &members {
            let json = serde_json::to_value(member).expect("variant is representable in JSON");
            assert_eq!(json["type"], corporate_action_tag(member));
            // Parsing it back must succeed: a name that is serialised
            // but cannot be parsed is only a contract on paper.
            let parsed: CorporateActionDto =
                serde_json::from_value(json).expect("variant can be parsed back");
            assert_eq!(corporate_action_tag(&parsed), corporate_action_tag(member));
            member
                .to_domain()
                .expect("variant reaches the domain layer");
        }
    }

    #[test]
    fn every_offer_member_names_itself_in_json() {
        let members = [
            OfferExerciseDto::Submitted {
                submission: Uuid::new_v4(),
                window: Uuid::new_v4(),
                instrument: Uuid::new_v4(),
                quantity: "5".into(),
            },
            OfferExerciseDto::Cancelled {
                submission: Uuid::new_v4(),
                quantity: "5".into(),
            },
            OfferExerciseDto::Settled {
                submission: Uuid::new_v4(),
                instrument: Uuid::new_v4(),
                custody: Uuid::new_v4(),
                quantity: "5".into(),
                gross: amount("5000.00"),
                fee: Some(amount("10.00")),
                accrued_interest: Some(amount("20.00")),
            },
        ];
        for member in &members {
            let json = serde_json::to_value(member).expect("variant is representable in JSON");
            assert_eq!(json["type"], offer_tag(member));
            let parsed: OfferExerciseDto =
                serde_json::from_value(json).expect("variant can be parsed back");
            assert_eq!(offer_tag(&parsed), offer_tag(member));
            member
                .to_domain()
                .expect("variant reaches the domain layer");
        }
    }

    /// The executability qualifier is mapped to an API string, and that string
    /// is part of the contract: the external agent uses it to decide whether the price
    /// can be trusted. An empty string instead of `indicative_previous_close`
    /// looks like a response rather than a refusal.
    ///
    /// The expected name is specified here by a SEPARATE exhaustive `match`,
    /// rather than taken from the function under test: a test that calls the same function
    /// will accept any answer it gives. A new variant breaks the test build.
    #[test]
    fn every_executability_names_itself_in_the_api() {
        fn expected(value: SourceExecutability) -> &'static str {
            match value {
                SourceExecutability::Executable => "executable",
                SourceExecutability::IndicativePreviousClose => "indicative_previous_close",
                SourceExecutability::Unknown => "unknown",
            }
        }
        for value in [
            SourceExecutability::Executable,
            SourceExecutability::IndicativePreviousClose,
            SourceExecutability::Unknown,
        ] {
            assert_eq!(executability(value), expected(value));
        }
    }

    /// A conversion failure names the other instrument instead of a pair of
    /// quantities: the client must be able to tell «this leg lost its history
    /// through a conversion» from «the journal holds too few units».
    #[test]
    fn an_unprojected_conversion_names_the_related_instrument() {
        use iaam_core::projection::lots::{LotKey, PositionFailure, UnprojectedPosition};

        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let related = InstrumentId::new_random();
        let failure = UnprojectedPosition {
            key: LotKey {
                account,
                instrument,
            },
            event: EventId::new_random(),
            reason: PositionFailure::ConversionDependsOnUnprojectedPosition {
                instrument: related,
            },
        };
        let dto = UnprojectedPositionDto::from_domain(&failure);
        assert_eq!(dto.account, account.inner());
        assert_eq!(dto.instrument, instrument.inner());
        assert_eq!(dto.related_instrument, Some(related.inner()));
        assert_eq!(dto.requested, None);
        assert_eq!(dto.available, None);
        let serialized = serde_json::to_value(&dto).expect("the failure serializes");
        assert_eq!(
            serialized["code"],
            "conversion_depends_on_unprojected_position"
        );
        assert_eq!(
            serialized["related_instrument"],
            serde_json::json!(related.inner())
        );
    }

    /// The reason a position remains unpriced is what
    /// its owner will see instead of an amount. Replacing it with an empty string
    /// means showing «no price» without explaining why.
    ///
    /// The expected name is specified by a separate exhaustive `match`
    /// using string literals, rather than through the function under test
    /// or a domain method. The test therefore catches an incorrect code and must
    /// break the build when a new reason variant is added.
    /// Additional checks require codes to be non-empty and distinct:
    /// using the same code conceals the specific reason for the lack of coverage.
    #[test]
    fn every_uncovered_reason_names_itself_in_the_api() {
        use iaam_core::returns::{NotComputable, UncoveredReason};
        use std::collections::HashSet;

        fn expected(value: &UncoveredReason) -> &'static str {
            match value {
                UncoveredReason::NoObservation => "no_observation",
                UncoveredReason::TooOld => "too_old",
                UncoveredReason::AmbiguousVenue => "ambiguous_venue",
                UncoveredReason::AmbiguousCandidate => "ambiguous_candidate",
                UncoveredReason::IncompatibleUnits => "incompatible_units",
                UncoveredReason::NotComputable { reason } => match reason {
                    NotComputable::PositionNotProjected { .. } => "position_not_projected",
                    NotComputable::AccruedInterestUnknown { .. } => "accrued_interest_unknown",
                    NotComputable::MissingPrice { .. } => "missing_price",
                    NotComputable::MissingFxRate { .. } => "missing_fx_rate",
                    NotComputable::QuotationBasisUnknown { .. } => "quotation_basis_unknown",
                    NotComputable::QuotationBasisContradictsEvidence { .. } => {
                        "quotation_basis_contradicts_evidence"
                    }
                    NotComputable::RemainingFaceUnknown { .. } => "remaining_face_unknown",
                    NotComputable::SolverRefused { .. } => "solver_refused",
                    NotComputable::NoExternalFlows => "no_external_flows",
                    NotComputable::StateNewerThanReport { .. } => "state_newer_than_report",
                    NotComputable::Numeric { .. } => "numeric",
                    NotComputable::UnsupportedFinancing { .. } => "unsupported_financing",
                    NotComputable::ScheduleMissing { .. } => "schedule_missing",
                    NotComputable::AccruedObservationMissing { .. } => {
                        "accrued_observation_missing"
                    }
                    NotComputable::CouponUndetermined { .. } => "coupon_undetermined",
                    NotComputable::OutsideScheduleCoverage { .. } => "outside_schedule_coverage",
                    NotComputable::OverlappingScheduleCoverage { .. } => {
                        "overlapping_schedule_coverage"
                    }
                    NotComputable::PrincipalUnknown { .. } => "principal_unknown",
                    NotComputable::ExitNotExecutable => "exit_not_executable",
                    NotComputable::NonPositiveDuration { .. } => "non_positive_duration",
                    NotComputable::NonPositiveInitialCapital => "non_positive_initial_capital",
                    NotComputable::NegativeTerminalWealth => "negative_terminal_wealth",
                    NotComputable::AcquisitionBasisUnknown => "acquisition_basis_unknown",
                    NotComputable::AccruedInterestAtAcquisitionUnknown => {
                        "accrued_interest_at_acquisition_unknown"
                    }
                    NotComputable::HistoricalReceiptsUnknown => "historical_receipts_unknown",
                    NotComputable::CohortGap { .. } => "cohort_gap",
                    NotComputable::CurrencyMismatch { .. } => "currency_mismatch",
                    NotComputable::CurrencyFormulaUnknown { .. } => "currency_formula_unknown",
                    NotComputable::ExpenseUnknown => "expense_unknown",
                },
            }
        }

        let instrument = InstrumentId::new_random();
        let account = AccountId::new_random();
        let date = time::macros::date!(2026 - 08 - 28);
        let values = [
            UncoveredReason::NoObservation,
            UncoveredReason::TooOld,
            UncoveredReason::AmbiguousVenue,
            UncoveredReason::AmbiguousCandidate,
            UncoveredReason::NotComputable {
                reason: NotComputable::PositionNotProjected {
                    account,
                    instrument,
                },
            },
            UncoveredReason::NotComputable {
                reason: NotComputable::MissingPrice { instrument },
            },
            UncoveredReason::NotComputable {
                reason: NotComputable::MissingFxRate {
                    from: CurrencyCode::Rub,
                    to: CurrencyCode::Usd,
                    date,
                },
            },
            UncoveredReason::NotComputable {
                reason: NotComputable::QuotationBasisUnknown { instrument },
            },
            UncoveredReason::NotComputable {
                reason: NotComputable::QuotationBasisContradictsEvidence { instrument },
            },
            UncoveredReason::NotComputable {
                reason: NotComputable::RemainingFaceUnknown { instrument },
            },
            UncoveredReason::NotComputable {
                reason: NotComputable::PrincipalUnknown {
                    cause: PrincipalUnknownReason::IndexedFaceValueToMaturity,
                },
            },
            UncoveredReason::NotComputable {
                reason: NotComputable::SolverRefused {
                    refusal: SolverRefusal::TooFewFlows,
                },
            },
            UncoveredReason::NotComputable {
                reason: NotComputable::NoExternalFlows,
            },
            UncoveredReason::NotComputable {
                reason: NotComputable::StateNewerThanReport {
                    last_event: date,
                    as_of: date,
                },
            },
            UncoveredReason::NotComputable {
                reason: NotComputable::Numeric { code: "overflow" },
            },
            UncoveredReason::NotComputable {
                reason: NotComputable::UnsupportedFinancing { account },
            },
            UncoveredReason::NotComputable {
                reason: NotComputable::ScheduleMissing { instrument },
            },
            UncoveredReason::NotComputable {
                reason: NotComputable::AccruedObservationMissing { instrument },
            },
            UncoveredReason::NotComputable {
                reason: NotComputable::CouponUndetermined { instrument },
            },
            UncoveredReason::NotComputable {
                reason: NotComputable::OutsideScheduleCoverage { instrument },
            },
            UncoveredReason::NotComputable {
                reason: NotComputable::OverlappingScheduleCoverage { instrument },
            },
            UncoveredReason::NotComputable {
                reason: NotComputable::ExitNotExecutable,
            },
            UncoveredReason::NotComputable {
                reason: NotComputable::CurrencyFormulaUnknown { instrument },
            },
        ];
        for value in &values {
            let expected = expected(value);
            assert_eq!(uncovered_reason(value), expected);
        }

        let codes: Vec<_> = values.iter().map(uncovered_reason).collect();
        assert!(
            codes.iter().all(|code| !code.is_empty()),
            "reason code must not be empty"
        );
        let duplicate = codes
            .iter()
            .enumerate()
            .find_map(|(index, code)| codes[..index].contains(code).then_some(*code));
        let unique_codes = codes.iter().copied().collect::<HashSet<_>>();
        assert_eq!(
            unique_codes.len(),
            codes.len(),
            "duplicate reason code: {}",
            duplicate.unwrap_or("<unknown>")
        );
    }

    /// The observation time is included in the report as a string, while an unknown time
    /// is omitted from the response rather than replaced with an empty string.
    #[test]
    fn a_timestamp_travels_as_rfc_3339_in_utc() {
        let value =
            OffsetDateTime::from_unix_timestamp(1_787_000_000).expect("timestamp is representable");
        assert_eq!(
            format_timestamp(Some(value)),
            Some("2026-08-17T20:53:20Z".to_owned())
        );
        assert_eq!(format_timestamp(None), None);
    }

    /// An amount cannot exist without a currency: if the currency were optional,
    /// a missing field would have to be replaced with something — and it would be
    /// replaced with the rouble, because that is more convenient.
    #[test]
    fn an_amount_without_a_currency_is_not_representable() {
        let raw = serde_json::json!({ "amount": "100.00" });
        assert!(serde_json::from_value::<AmountDto>(raw).is_err());
    }

    /// The one account these conversions resolve against.
    ///
    /// Built from a view rather than reached for: the conversion takes a
    /// directory now, so a test that did not supply one would be testing a
    /// signature that does not exist.
    fn directory() -> AccountDirectory {
        AccountDirectory::from_accounts(vec![iaam_app::ports::AccountDetailView {
            id: AccountId(Uuid::from_u128(3)),
            title: "Main".to_owned(),
            institution: None,
            provider: None,
            provider_account_id: None,
            cash_class: None,
            negative_balance_expectation: None,
            aliases: Vec::new(),
            declared_by: None,
        }])
    }

    fn income_operation(kind: Option<IncomeKindDto>) -> OperationDto {
        OperationDto {
            account: Uuid::from_u128(3).to_string(),
            kind: OperationKindDto::Income {
                instrument: Some(Uuid::from_u128(7)),
                amount: "1200.00".to_owned(),
                currency: CurrencyDto::Rub,
                kind,
            },
            dates: OperationDatesDto::default(),
            idempotency_key: None,
            source_operation_id: None,
            source_category: None,
            owner_category: None,
            source_code: None,
            source_kind: None,
            description: None,
        }
    }

    #[test]
    fn securities_transfer_out_input_preserves_instrument_and_quantity() {
        let instrument = Uuid::from_u128(7);
        let kind: OperationKindDto = serde_json::from_value(serde_json::json!({
            "type": "securities_transfer_out", "instrument": instrument, "quantity": "2.5"
        }))
        .unwrap();
        let mut operation = income_operation(None);
        operation.kind = kind;
        assert!(matches!(operation.kind_to_domain().unwrap(),
            OperationKind::SecuritiesTransferOut { instrument: id, quantity }
            if id == InstrumentId(instrument) && quantity == Dec::new("2.5".parse().unwrap())));
    }

    #[test]
    fn currency_exchange_input_preserves_both_posted_amounts() {
        let kind: OperationKindDto = serde_json::from_value(serde_json::json!({
            "type": "currency_exchange",
            "sold": {"amount": "100.00", "currency": "RUB"},
            "bought": {"amount": "1.25", "currency": "USD"}
        }))
        .unwrap();
        let mut operation = income_operation(None);
        operation.kind = kind;
        assert!(matches!(operation.kind_to_domain().unwrap(),
            OperationKind::CurrencyExchange { sold, bought }
            if sold == Money::new(PostedMinor::new(10000), iaam_core::money::CurrencyCode::Rub)
                && bought == Money::new(PostedMinor::new(125), iaam_core::money::CurrencyCode::Usd)));
    }

    #[test]
    fn the_api_does_not_drop_the_income_kind() {
        // The journal already stores the kind: losing it in transport means
        // withholding from the external agent information the system has.
        assert!(matches!(
            income_operation(Some(IncomeKindDto::Coupon))
                .to_domain(&directory())
                .unwrap()
                .kind,
            OperationKind::Income {
                kind: Some(IncomeKind::Coupon),
                ..
            }
        ));
        assert!(matches!(
            income_operation(Some(IncomeKindDto::DepositInterest))
                .to_domain(&directory())
                .unwrap()
                .kind,
            OperationKind::Income {
                kind: Some(IncomeKind::DepositInterest),
                ..
            }
        ));
    }

    #[test]
    fn an_income_without_a_kind_stays_without_one() {
        // The absence of the field means «not asserted», not «dividend».
        assert!(matches!(
            income_operation(None).to_domain(&directory()).unwrap().kind,
            OperationKind::Income { kind: None, .. }
        ));
    }

    #[test]
    fn securities_lending_income_survives_the_api_and_report_dtos() {
        let dto = income_operation(Some(IncomeKindDto::SecuritiesLendingIncome));
        let value = serde_json::to_value(&dto).unwrap();
        assert_eq!(value["kind"], "securities_lending_income");
        let restored: OperationDto = serde_json::from_value(value).unwrap();
        assert!(matches!(
            restored.to_domain(&directory()).unwrap().kind,
            OperationKind::Income {
                kind: Some(IncomeKind::SecuritiesLendingIncome),
                ..
            }
        ));

        let earning = EarningSourceAmountDto {
            account: Uuid::from_u128(3),
            instrument: None,
            category: None,
            income_kind: Some(IncomeKindDto::from_domain(
                IncomeKind::SecuritiesLendingIncome,
            )),
            amount: "12.00".to_owned(),
        };
        let value = serde_json::to_value(earning).unwrap();
        assert_eq!(value["income_kind"], "securities_lending_income");
        assert!(value.get("instrument").is_none());
        assert!(value.get("category").is_none());
    }

    #[test]
    fn an_income_kind_survives_a_json_round_trip() {
        let dto = income_operation(Some(IncomeKindDto::Dividend));
        let text = serde_json::to_string(&dto).unwrap();
        assert!(text.contains(r#""kind":"dividend""#), "{text}");
        let restored: OperationDto = serde_json::from_str(&text).unwrap();
        assert!(matches!(
            restored.to_domain(&directory()).unwrap().kind,
            OperationKind::Income {
                kind: Some(IncomeKind::Dividend),
                ..
            }
        ));
    }

    #[test]
    fn every_verdict_reaches_the_wire_with_the_field_that_explains_it() {
        // The verdict is the response to the external agent. A missing field leaves
        // it with the code «rejected» and no indication of exactly what to fix:
        // such a response is worse than no response, because it looks complete.
        let event = EventId::new_random();
        let provisional = VerdictDto::from_domain(1, &Verdict::Provisional { event });
        assert_eq!(provisional.verdict.code(), "provisional");
        assert_eq!(
            provisional.row, 1,
            "line number is included in the response unchanged"
        );
        assert_eq!(provisional.event_id, Some(event.inner()));

        let duplicate = VerdictDto::from_domain(2, &Verdict::Duplicate { existing: event });
        assert_eq!(duplicate.event_id, Some(event.inner()));

        let possible_event = EventId::new_random();
        let possible = VerdictDto::from_domain(
            3,
            &Verdict::PossibleDuplicate {
                event: possible_event,
                of: event,
                level: iaam_app::ingest::dedup::DedupLevel::Probabilistic,
            },
        );
        assert_eq!(possible.verdict.code(), "possible_duplicate");
        assert_eq!(possible.event_id, Some(possible_event.inner()));
        assert_eq!(possible.of_event_id, Some(event.inner()));
        assert_eq!(possible.level, Some(5));

        let needs = VerdictDto::from_domain(
            3,
            &Verdict::NeedsClassification {
                question: "what kind of transaction is this?".into(),
            },
        );
        assert_eq!(
            needs.detail.as_deref(),
            Some("what kind of transaction is this?")
        );

        let unsupported = VerdictDto::from_domain(
            4,
            &Verdict::Unsupported {
                reason: "derivatives outside the perimeter".into(),
            },
        );
        assert_eq!(
            unsupported.detail.as_deref(),
            Some("derivatives outside the perimeter")
        );

        let rejected = VerdictDto::from_domain(
            5,
            &Verdict::Rejected {
                rejection: Rejection {
                    field: "amount".into(),
                    expected: "positive value".into(),
                    actual: "-1".into(),
                },
            },
        );
        assert_eq!(rejected.field.as_deref(), Some("amount"));
        assert_eq!(
            rejected.expected.as_deref(),
            Some("positive value"),
            "without an expected value, the refusal does not explain what to fix"
        );
        assert_eq!(rejected.actual.as_deref(), Some("-1"));
    }

    #[test]
    fn an_issued_token_never_reaches_the_debug_output() {
        // The response containing the token is shown once — and that is the only time it
        // exists in the clear. A derived `Debug` would send it
        // to the very first log, and the log outlives both the process and the token itself.
        const ISSUED: &str = "0123456789abcdef0123456789abcdef";
        let response = IssuedTokenDto {
            id: Uuid::new_v4(),
            token: ISSUED.into(),
            label: "home agent".into(),
            scope: TokenScopeDto::Agent,
        };

        let printed = format!("{response:?}");
        assert!(
            !printed.contains(ISSUED),
            "token leaked into debug output: {printed}"
        );
        assert!(
            printed.contains("home agent"),
            "the label is not secret and must remain visible: {printed}"
        );
    }

    #[test]
    fn a_missing_accrued_observation_serialises_with_a_distinct_reason() {
        let instrument = InstrumentId::new_random();
        let dto = ComputedDto::from_dec(&Computed::NotComputable {
            reason: NotComputable::AccruedObservationMissing { instrument },
        });

        assert_eq!(
            dto.not_computable.map(NotComputableCodeDto::code),
            Some("accrued_observation_missing")
        );
        assert!(
            dto.detail
                .as_deref()
                .is_some_and(|detail| detail.contains("accrued interest observation"))
        );
    }
    #[test]
    fn principal_unknown_names_the_face_value_that_is_missing() {
        let cases = [
            (
                PrincipalUnknownReason::InitialFaceValue,
                "initial face value is unknown",
            ),
            (
                PrincipalUnknownReason::IndexedFaceValueToMaturity,
                "future indexed face value to maturity is unknown",
            ),
            (
                PrincipalUnknownReason::QuotationConversion,
                "face value for converting the quotation is unknown",
            ),
        ];
        for (cause, expected_detail) in cases {
            let dto = ComputedDto::from_dec(&Computed::NotComputable {
                reason: NotComputable::PrincipalUnknown { cause },
            });
            assert_eq!(
                dto.not_computable.map(NotComputableCodeDto::code),
                Some("principal_unknown")
            );
            assert_eq!(dto.detail.as_deref(), Some(expected_detail));
        }
    }
    #[test]
    fn overlapping_accrual_serialises_with_a_distinct_reason() {
        let instrument = InstrumentId::new_random();
        let dto = ComputedDto::from_dec(&Computed::NotComputable {
            reason: NotComputable::OverlappingScheduleCoverage { instrument },
        });

        assert_eq!(
            dto.not_computable.map(NotComputableCodeDto::code),
            Some("overlapping_schedule_coverage")
        );
        assert!(
            dto.detail
                .as_deref()
                .is_some_and(|detail| detail.contains("multiple schedule periods"))
        );
    }
    #[test]
    fn an_accrued_mismatch_issue_names_totals_currencies_and_quantity() {
        let text = issue(&MaterialIssue::AccruedInterestMismatch {
            instrument: InstrumentId::new_random(),
            computed: Dec::new(Decimal::new(1_517, 2)),
            computed_currency: CurrencyCode::Usd,
            observed: Dec::new(Decimal::new(2_240, 2)),
            observed_currency: CurrencyCode::Rub,
            quantity: iaam_core::money::Quantity(Dec::new(Decimal::new(100, 0))),
            date: time::macros::date!(2026 - 08 - 26),
        });

        assert!(text.contains("15.17 USD"));
        assert!(text.contains("22.40 RUB"));
        assert!(text.contains("100"));
    }

    #[test]
    fn grouped_unverifiable_postings_name_count_and_date_range() {
        // The count and period boundaries replace repetitive itemised lines:
        // the owner understands the scale of the problem and knows what to backfill.
        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let text = issue(&MaterialIssue::ScheduledPostingsUnverifiable {
            account,
            instrument,
            kind: PostingKind::Coupon,
            reason: iaam_core::returns::UnverifiableReason::PaymentDateUnknown,
            count: 5,
            first_date: time::macros::date!(2026 - 01 - 15),
            last_date: time::macros::date!(2026 - 05 - 15),
        });

        assert_eq!(
            text,
            format!(
                "the 5 payments of type coupon for instrument {} in account {} from 2026-01-15 to 2026-05-15 cannot be reconciled: payment_date_unknown",
                instrument.inner(),
                account.inner()
            )
        );
    }

    #[test]
    fn zero_reinvestment_note_is_present_in_serialized_metrics_body() {
        let computed = iaam_core::returns::zero_reinvestment::zero_reinvestment_metrics(
            Vec::new(),
            iaam_core::money::CalcMoney::new(Dec::new(Decimal::new(100, 0)), CurrencyCode::Rub),
            time::macros::date!(2026 - 01 - 01),
            time::macros::date!(2027 - 01 - 01),
        );
        let Computed::Value(metrics) = computed else {
            panic!("simple metrics should be computable");
        };
        let json = serde_json::to_value(ZeroReinvestmentMetricsDto::from_domain(&metrics))
            .expect("metrics should be representable as JSON");
        let note = json["zero_reinvestment_note"]
            .as_str()
            .expect("the assumption should be a string in the body");
        assert!(!note.is_empty());
        assert!(note.contains("Coupons"));
        assert!(note.contains("reinvested"));
    }

    #[test]
    fn an_unknown_termination_value_serialises_with_a_reason_not_a_zero() {
        let dto = BondPositionAttributesDto::from_domain(&BondPositionAttributes {
            account: AccountId::new_random(),
            instrument: InstrumentId::new_random(),
            accrued_interest: Computed::Value(Dec::new(Decimal::from_str_exact("15.17").unwrap())),
            accrued_interest_payable_on_termination: Computed::NotComputable {
                reason: NotComputable::ExitNotExecutable,
            },
            next_posting_date: Some(time::macros::date!(2026 - 12 - 02)),
            next_principal_return_finality: Some(
                iaam_core::bond::finality::PrincipalReturnFinality::Final,
            ),
        });
        let json = serde_json::to_value(&dto).unwrap();
        assert!(json["accrued_interest_payable_on_termination"]["value"].is_null());
        assert_eq!(
            json["accrued_interest_payable_on_termination"]["not_computable"],
            "exit_not_executable"
        );
        assert_eq!(json["next_posting_date"], "2026-12-02");
        assert_eq!(json["next_principal_return_finality"], "final");
    }

    #[test]
    fn a_refusal_to_compute_says_what_exactly_was_missing() {
        // `not_computable` provides the code, `detail` provides the specifics: which
        // instrument, which currency pair, which date. An empty explanation
        // turns «not computed» into «reason unknown».
        let instrument = InstrumentId::new_random();
        let missing_price = ComputedDto::from_dec(&Computed::NotComputable {
            reason: NotComputable::MissingPrice { instrument },
        });
        assert_eq!(missing_price.value, None);
        assert_eq!(
            missing_price.not_computable.map(NotComputableCodeDto::code),
            Some("missing_price")
        );
        let detail = missing_price.detail.expect("explanation");
        assert!(
            detail.contains(&instrument.inner().to_string()),
            "the explanation must identify the instrument: {detail}"
        );

        let no_flows = ComputedDto::from_dec(&Computed::NotComputable {
            reason: NotComputable::NoExternalFlows,
        });
        assert_eq!(
            no_flows.detail.as_deref(),
            Some("no flows crossing the perimeter boundary")
        );

        let refused = ComputedDto::from_dec(&Computed::NotComputable {
            reason: NotComputable::SolverRefused {
                refusal: SolverRefusal::NoSignChange,
            },
        });
        let detail = refused.detail.expect("explanation");
        assert!(!detail.is_empty());
        assert_ne!(
            detail, "no flows crossing the perimeter boundary",
            "different reasons must be explained differently"
        );
    }

    #[test]
    fn the_wire_explains_where_the_money_came_from() {
        let provenance = PriceProvenance {
            price_kind: Some("legal_close".to_owned()),
            origin: PriceOrigin::OwnerAsserted,
            venue: Some("moex".to_owned()),
            quotation_basis: iaam_core::valuation::QuotationBasis::PercentOfRemainingFace,
            basis_evidence: "iss:engines/stock/markets/bonds".to_owned(),
            observed_at: Some(time::macros::datetime!(2026-08-26 08:00:00 UTC)),
            valuation_policy_version: 1,
            source_priority_version: 1,
            carry_forward_limit: 10,
            price_max_age: 30,
        };

        let dto = PriceProvenanceDto::from_domain(&provenance);
        assert_eq!(
            dto.quotation_basis,
            QuotationBasisDto::PercentOfRemainingFace
        );
        assert_eq!(
            dto.basis_evidence.as_deref(),
            Some("iss:engines/stock/markets/bonds")
        );
    }
    /// Mapping a domain status to the DTO is where `Proven`
    /// and `Contradicts` can be swapped without breaking either the build,
    /// or any existing test: both are exposed as strings, and so far
    /// only `NotProven` has passed through `from_domain`. A swapped
    /// a pair would deem a contradictory record proven — exactly
    /// what the view must distinguish.
    #[test]
    fn domain_status_to_dto_does_not_confuse_branches() {
        use iaam_app::scenarios::market_reference::QuotationBasisStatus;

        assert_eq!(
            QuotationBasisStatusDto::from_domain(QuotationBasisStatus::Proven),
            QuotationBasisStatusDto::Proven
        );
        assert_eq!(
            QuotationBasisStatusDto::from_domain(QuotationBasisStatus::Contradicts),
            QuotationBasisStatusDto::Contradicts
        );
        assert_eq!(
            QuotationBasisStatusDto::from_domain(QuotationBasisStatus::NotProven),
            QuotationBasisStatusDto::NotProven
        );
    }

    #[test]
    fn each_basis_status_names_itself_in_api() {
        use std::collections::HashSet;

        let values = [
            QuotationBasisStatusDto::Proven,
            QuotationBasisStatusDto::Contradicts,
            QuotationBasisStatusDto::NotProven,
        ];
        let expected = ["proven", "contradicts", "not_proven"];
        let codes: Vec<_> = values
            .iter()
            .map(|value| {
                serde_json::to_value(value)
                    .expect("status can be represented as JSON")
                    .as_str()
                    .expect("status code is a string")
                    .to_owned()
            })
            .collect();

        for (value, expected) in codes.iter().zip(expected) {
            assert_eq!(value, expected);
        }
        let duplicate = codes
            .iter()
            .enumerate()
            .find_map(|(index, code)| codes[..index].contains(code).then_some(code));
        let unique_codes = codes.iter().collect::<HashSet<_>>();
        assert_eq!(
            unique_codes.len(),
            codes.len(),
            "duplicate status code: {}",
            duplicate.map(|code| code.as_str()).unwrap_or("<unknown>")
        );
    }

    fn claim_check(claim: ControlClaim, outcome: ClaimOutcome) -> ClaimCheck {
        ClaimCheck {
            claim,
            outcome,
            // Stated rather than defaulted: a basis exists to describe a real
            // fold, and a placeholder standing in for one is the shape §4.9
            // forbids. One March event over an asserted start is the ordinary
            // case these rendering tests are about.
            basis: iaam_core::reconciliation::check::ObservationBasis {
                folded: iaam_core::reconciliation::observed::FoldSpan {
                    events: 1,
                    first: Some(time::macros::date!(2026 - 03 - 10)),
                    last: Some(time::macros::date!(2026 - 03 - 10)),
                },
                start: iaam_core::reconciliation::check::ObservedStart::Asserted,
                compared: iaam_core::reconciliation::check::Compared::Level,
            },
        }
    }

    fn rendered(check: &ClaimCheck) -> serde_json::Value {
        serde_json::to_value(ClaimOutcomeDto::from_domain(check)).expect("claim outcome renders")
    }

    fn cash_balance(minor: i64) -> ControlClaim {
        ControlClaim::CashBalance {
            currency: CurrencyCode::Rub,
            amount: PostedMinor::new(minor),
            at: iaam_core::reconciliation::claim::BalancePoint::Closing,
        }
    }

    /// The outcome object carries `code` plus **exactly one** of the three details,
    /// and `matched` carries none. A renderer that filled a second key would let an
    /// agent read a stale discrepancy off an excepted outcome.
    #[test]
    fn each_claim_outcome_renders_only_its_own_detail() {
        let discrepancy = iaam_core::reconciliation::check::Discrepancy {
            field: "amount",
            claimed: ClaimValue::Money {
                amount: PostedMinor::new(1_000),
                currency: CurrencyCode::Rub,
            },
            observed: ClaimValue::Money {
                amount: PostedMinor::new(400),
                currency: CurrencyCode::Rub,
            },
            delta: ClaimValue::Money {
                amount: PostedMinor::new(600),
                currency: CurrencyCode::Rub,
            },
            reason: None,
        };
        let cases = [
            (ClaimOutcome::Matched, "matched", Vec::<&str>::new()),
            (
                ClaimOutcome::Discrepant(discrepancy),
                "discrepant",
                vec!["discrepancy"],
            ),
            (
                ClaimOutcome::NotComparable {
                    reason: iaam_core::reconciliation::check::NotComparable::NoJournalCoverage,
                },
                "not_comparable",
                vec!["reason"],
            ),
            (
                ClaimOutcome::Excepted {
                    exception:
                        iaam_core::reconciliation::check::ReconciliationException::UnsupportedRepoEncumbrance,
                },
                "excepted",
                vec!["exception"],
            ),
        ];

        for (outcome, code, present) in cases {
            let value = rendered(&claim_check(cash_balance(1_000), outcome));
            let outcome = &value["outcome"];
            assert_eq!(outcome["code"], code);
            for key in ["discrepancy", "reason", "exception"] {
                assert_eq!(
                    outcome.get(key).is_some(),
                    present.contains(&key),
                    "{code} rendered {key} as {outcome}"
                );
            }
        }

        let discrepant = rendered(&claim_check(
            cash_balance(1_000),
            ClaimOutcome::Discrepant(discrepancy),
        ));
        assert_eq!(
            discrepant["outcome"]["discrepancy"],
            serde_json::json!({
                "field": "amount",
                "claimed": { "money": { "amount": "10.00", "currency": "RUB" } },
                "observed": { "money": { "amount": "4.00", "currency": "RUB" } },
                "delta": { "money": { "amount": "6.00", "currency": "RUB" } },
            })
        );
    }

    /// `iaam-k3gh.13`: a discrepancy with a proven cause renders it as a code
    /// beside the four numbers, and one without renders no `reason` key at
    /// all — not `null` — matching how every other closed vocabulary in this
    /// contract behaves when its value is absent.
    #[test]
    fn a_discrepancy_renders_its_reason_only_when_one_is_known() {
        let unexplained = iaam_core::reconciliation::check::Discrepancy {
            field: "amount",
            claimed: ClaimValue::Money {
                amount: PostedMinor::new(1_000),
                currency: CurrencyCode::Rub,
            },
            observed: ClaimValue::Money {
                amount: PostedMinor::new(400),
                currency: CurrencyCode::Rub,
            },
            delta: ClaimValue::Money {
                amount: PostedMinor::new(600),
                currency: CurrencyCode::Rub,
            },
            reason: None,
        };
        let value = rendered(&claim_check(
            cash_balance(1_000),
            ClaimOutcome::Discrepant(unexplained),
        ));
        assert!(
            value["outcome"]["discrepancy"]
                .as_object()
                .expect("discrepancy renders as an object")
                .get("reason")
                .is_none(),
            "an unproven cause renders no key at all: {value}"
        );

        let explained = iaam_core::reconciliation::check::Discrepancy {
            reason: Some(
                iaam_core::reconciliation::check::DiscrepancyReason::OpeningExcludedByDayBoundary,
            ),
            ..unexplained
        };
        let value = rendered(&claim_check(
            cash_balance(1_000),
            ClaimOutcome::Discrepant(explained),
        ));
        assert_eq!(
            value["outcome"]["discrepancy"]["reason"],
            "opening_excluded_by_day_boundary"
        );
    }

    /// A turnover asserts two values. A single `claimed` would have to pick one of
    /// them, and the reader could not tell which.
    #[test]
    fn a_cash_turnover_claim_renders_debit_and_credit_and_no_single_claimed() {
        let value = rendered(&claim_check(
            ControlClaim::CashTurnover {
                currency: CurrencyCode::Rub,
                debit: PostedMinor::new(1_500),
                credit: PostedMinor::new(2_500),
            },
            ClaimOutcome::Matched,
        ));

        assert_eq!(value["claim"]["kind"], "cash_turnover");
        assert_eq!(value["claim"]["debit"], "15.00");
        assert_eq!(value["claim"]["credit"], "25.00");
        assert!(
            value["claim"].get("claimed").is_none(),
            "a turnover has two sides, not one claimed value: {value}"
        );
    }

    /// A quantity is not money and must not be rendered as though it were.
    #[test]
    fn a_position_quantity_claim_renders_a_tagged_quantity() {
        let value = rendered(&claim_check(
            ControlClaim::PositionQuantity {
                instrument: InstrumentId::new_random(),
                quantity: iaam_core::money::Quantity(Dec::new(rust_decimal::Decimal::from(10))),
                at: iaam_core::reconciliation::claim::BalancePoint::Closing,
            },
            ClaimOutcome::Matched,
        ));

        assert_eq!(value["claim"]["kind"], "position_quantity");
        assert_eq!(
            value["claim"]["claimed"],
            serde_json::json!({ "quantity": "10" })
        );
    }

    fn source_channel(parser: &str, document: Option<&str>) -> SourceChannel {
        SourceChannel {
            source: iaam_core::ids::SourceId::new_random(),
            parser_version: ParserVersion(parser.to_owned()),
            document: document.and_then(|hex| RawHash::parse(&hex.repeat(64))),
        }
    }

    /// Independence needs the document, not the source: two channels sharing a
    /// parser version differ only by document, and the DTO must show it.
    #[test]
    fn evidence_renders_the_documents_that_decide_independence() {
        let confirming = source_channel("shared/1", Some("c"));
        let confirmed = source_channel("shared/1", Some("d"));
        assert!(
            !confirming.is_independent_of(&confirmed),
            "a shared parser version is not independence"
        );
        let evidence = Evidence::from_match(
            Ground::BrokerApiAgreesWithStatement,
            confirming,
            confirmed,
            std::collections::BTreeSet::from([Dimension::Cash]),
        )
        .expect("evidence");

        let value =
            serde_json::to_value(EvidenceDto::from_domain(&evidence)).expect("evidence renders");
        assert_eq!(value["confirming_parser"], "shared/1");
        assert_eq!(value["confirmed_parser"], "shared/1");
        assert_eq!(value["confirming_document"], "c".repeat(64));
        assert_eq!(value["confirmed_document"], "d".repeat(64));
        assert_ne!(value["confirming_document"], value["confirmed_document"]);
    }

    /// Two absent documents compare equal, so the pair is **not** independent —
    /// the case a reader would most easily assume it was. The DTO renders the
    /// absence as absence rather than as two indistinguishable blanks.
    #[test]
    fn two_absent_documents_are_not_independent_and_render_as_absent() {
        let confirming = source_channel("api/1", None);
        let confirmed = source_channel("api/2", None);
        assert!(
            !confirming.is_independent_of(&confirmed),
            "an absent document is not a distinct document"
        );
        let evidence = Evidence::from_match(
            Ground::BrokerApiAgreesWithStatement,
            confirming,
            confirmed,
            std::collections::BTreeSet::from([Dimension::Cash]),
        )
        .expect("evidence");

        let value =
            serde_json::to_value(EvidenceDto::from_domain(&evidence)).expect("evidence renders");
        assert_eq!(value["level"], "accepted_internal");
        assert!(
            value.get("confirming_document").is_none(),
            "an absent document is omitted, not blank: {value}"
        );
        assert!(
            value.get("confirmed_document").is_none(),
            "an absent document is omitted, not blank: {value}"
        );
    }

    fn answer(word: &str) -> AnswerImportQuestionRequest {
        AnswerImportQuestionRequest {
            answer: word.to_owned(),
            account: None,
            origin: None,
            income_kind: None,
            // Absent, which is `this_row`: these tests are about what one
            // answer says, not about how far it reaches.
            settles: None,
        }
    }

    #[test]
    fn an_answer_that_names_no_account_refuses_one() {
        // The mistake this catches is not untidiness. A caller that sends an
        // account beside `received` believes it answered
        // `received_from_own_account`, and the two say different things about
        // where the money came from. Applying the answer it typed rather than
        // the one it meant settles the row wrongly and says nothing.
        for word in ["paid", "received", "fee", "income", "refund"] {
            let request = AnswerImportQuestionRequest {
                account: Some(Uuid::new_v4()),
                ..answer(word)
            };
            let rejection = request
                .to_domain()
                .expect_err("an account the answer does not take is refused");
            assert_eq!(rejection.field, "account");
            assert!(
                rejection.expected.contains(word),
                "the refusal names the answer that was given: {rejection:?}"
            );
        }
    }

    #[test]
    fn the_two_answers_that_name_an_account_still_take_one() {
        for word in ["sent_to_own_account", "received_from_own_account"] {
            let account = Uuid::new_v4();
            let request = AnswerImportQuestionRequest {
                account: Some(account),
                ..answer(word)
            };
            let decision = request.to_domain().expect("the account is required here");
            assert!(decision.shape().needs_account());
            // And absence is still the malformed answer it always was.
            let rejection = answer(word)
                .to_domain()
                .expect_err("this answer is incomplete without an account");
            assert_eq!(rejection.field, "account");
            assert_eq!(rejection.actual, "absent");
        }
    }

    #[test]
    fn only_the_fee_answer_carries_an_origin() {
        for word in [
            "sent_to_own_account",
            "received_from_own_account",
            "paid",
            "received",
            "income",
            "refund",
        ] {
            let request = AnswerImportQuestionRequest {
                account: matches!(word, "sent_to_own_account" | "received_from_own_account")
                    .then(Uuid::new_v4),
                origin: Some(FeeOriginDto::Brokerage),
                ..answer(word)
            };
            let rejection = request
                .to_domain()
                .expect_err("an origin the answer does not take is refused");
            assert_eq!(rejection.field, "origin");
            // The value is named as the caller spelled it, not as Rust spells it.
            assert_eq!(rejection.actual, "brokerage");
        }
        let accepted = AnswerImportQuestionRequest {
            origin: Some(FeeOriginDto::Depositary),
            ..answer("fee")
        }
        .to_domain()
        .expect("a fee carries its origin");
        assert_eq!(
            accepted,
            Answer::Fee {
                origin: FeeOrigin::Depositary
            }
        );
    }

    /// Only the income answer carries an earning's kind (`iaam-7l7v`).
    ///
    /// The same refusal as `origin`, and worth the second test for the pair it
    /// separates: a caller that sends a kind beside `refund` has confused money
    /// a counterparty returned with money the capital earned, and the reports
    /// keep the two in opposite columns — a refund is subtracted from what went
    /// out. Dropping the field would settle the row as the answer the caller
    /// typed while it believed it had said something else.
    #[test]
    fn only_the_income_answer_carries_an_earnings_kind() {
        for word in [
            "sent_to_own_account",
            "received_from_own_account",
            "paid",
            "received",
            "fee",
            "refund",
        ] {
            let request = AnswerImportQuestionRequest {
                account: matches!(word, "sent_to_own_account" | "received_from_own_account")
                    .then(Uuid::new_v4),
                income_kind: Some(IncomeKindDto::DepositInterest),
                ..answer(word)
            };
            let rejection = request
                .to_domain()
                .expect_err("a kind the answer does not take is refused");
            assert_eq!(rejection.field, "income_kind");
            assert_eq!(rejection.actual, "deposit_interest");
        }

        // Absence on `income` is the owner naming no kind, not a malformed
        // answer: §4.9 records silence as silence.
        assert_eq!(
            answer("income").to_domain().expect("income needs no kind"),
            Answer::Income { kind: None }
        );
        assert_eq!(
            AnswerImportQuestionRequest {
                income_kind: Some(IncomeKindDto::Coupon),
                ..answer("income")
            }
            .to_domain()
            .expect("income carries the kind the owner named"),
            Answer::Income {
                kind: Some(IncomeKind::Coupon)
            }
        );
        assert_eq!(
            answer("refund")
                .to_domain()
                .expect("a refund names nothing"),
            Answer::Refund
        );
    }

    /// Every reach a group can publish is a word the answering call takes.
    ///
    /// A group says which single call settles the whole of it, and it says so in
    /// `settles`. A word this response published that the answer route did not
    /// parse would be the assessment telling a client to send something the
    /// server then refuses — which is the drift `iaam-ulib` catalogued one field
    /// over, where four publishers of one stored list could offer a word the
    /// answer path measures against another.
    #[test]
    fn every_reach_a_group_can_publish_is_a_word_the_answering_call_takes() {
        for reach in [AnswerReach::ThisRow, AnswerReach::EveryLikeRowInThisSession] {
            let asked = AnswerImportQuestionRequest {
                settles: Some(reach.code().to_owned()),
                ..answer("paid")
            };
            assert_eq!(
                asked
                    .to_reach()
                    .expect("a word a group published as its own reach"),
                reach,
                "a group offers a reach the answering call does not take"
            );
        }
    }
}
/// Report upload parameters. The route body is the workbook's binary bytes.
#[derive(Debug, Clone, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct DocumentParams {
    #[serde(default)]
    pub account: Option<Uuid>,
}

/// Report upload response.
///
/// `rows` carries a verdict per parsed row; `document_hash`, `source`,
/// `broker`, `format`, `parser_version` and the period are facts about the
/// document as a whole — one run over one file — and none of them varies row
/// to row, so none of them belongs on a `VerdictDto`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DocumentDto {
    pub document_hash: String,
    pub source: Uuid,
    pub broker: String,
    pub format: String,
    pub parser_version: String,
    #[serde(with = "iso_date::option")]
    #[schema(value_type = Option<String>, format = Date)]
    pub period_from: Option<Date>,
    #[serde(with = "iso_date::option")]
    #[schema(value_type = Option<String>, format = Date)]
    pub period_to: Option<Date>,
    /// One verdict per row the document was parsed into, in the order the
    /// parser produced them.
    pub rows: Vec<VerdictDto>,
}

/// Reconciliation range parameters.
#[derive(Debug, Clone, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct ReconciliationParams {
    pub account: Uuid,
    pub from: String,
    pub to: String,
}

/// Status of one measurement.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DimensionStatusDto {
    pub dimension: String,
    /// How far this measurement has been confirmed, as one of four words:
    /// `discrepant`, `provisional`, `accepted_internal`,
    /// `accepted_independent`.
    ///
    /// **What makes a confirmation independent is two channels, not two
    /// readings.** Facts reach the journal through a document this instance
    /// parses and through operations it fetches from the institution's own
    /// interface, and only agreement between those two raises a measurement to
    /// `accepted_independent`; agreement inside one source is
    /// `accepted_internal`, because one parser reading one document distorts
    /// both sides of that check identically. Loading the same statement again
    /// is the same channel and confirms nothing — it reproduces whatever the
    /// first reading got wrong — so a re-read document is never reported as a
    /// second source.
    pub status: String,
}

/// Reason for raising the status.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct EvidenceDto {
    pub ground: String,
    pub level: String,
    pub dimensions: Vec<String>,
    pub confirming_parser: String,
    pub confirmed_parser: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirming_document: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirmed_document: Option<String>,
}

impl EvidenceDto {
    pub(crate) fn from_domain(evidence: &iaam_core::reconciliation::Evidence) -> Self {
        Self {
            ground: evidence.ground().code().to_owned(),
            level: evidence.level().code().to_owned(),
            dimensions: evidence
                .dimensions()
                .into_iter()
                .map(|dimension| dimension.code().to_owned())
                .collect(),
            confirming_parser: evidence.confirming().parser_version.0.clone(),
            confirmed_parser: evidence.confirmed().parser_version.0.clone(),
            confirming_document: evidence
                .confirming()
                .document
                .as_ref()
                .map(|document| document.as_str().to_owned()),
            confirmed_document: evidence
                .confirmed()
                .document
                .as_ref()
                .map(|document| document.as_str().to_owned()),
        }
    }
}

/// A money or quantity value in a claim or discrepancy.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ClaimValueDto {
    Money {
        amount: String,
        currency: CurrencyDto,
    },
    Quantity(String),
}

/// The tagged claim asserted by a source.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ClaimDto {
    CashBalance {
        currency: CurrencyDto,
        /// `opening` or `closing`, as sent — see [`BalancePointDto`] for what
        /// each one includes and excludes, in particular the day boundary an
        /// opening figure draws around a reconstructed opening dated the same
        /// day.
        at: String,
        claimed: ClaimValueDto,
    },
    PositionQuantity {
        instrument: Uuid,
        /// `opening` or `closing`, as sent — see [`BalancePointDto`] for what
        /// each one includes and excludes, in particular the day boundary an
        /// opening figure draws around a reconstructed opening dated the same
        /// day.
        at: String,
        claimed: ClaimValueDto,
    },
    CashTurnover {
        currency: CurrencyDto,
        debit: String,
        credit: String,
    },
    FeesTotal {
        currency: CurrencyDto,
        claimed: ClaimValueDto,
    },
    IncomeTotal {
        currency: CurrencyDto,
        claimed: ClaimValueDto,
    },
    TaxWithheldTotal {
        currency: CurrencyDto,
        claimed: ClaimValueDto,
    },
}

/// What was asserted, what was observed, and the difference — plus, where the
/// system can prove one, why.
///
/// **Most discrepancies carry no `reason`, by design.** The four figures above
/// are usually enough on their own: the magnitude of `delta` is the clue, and
/// a client that already knows the domain reads `−0.14` as interest without
/// being told. `reason` exists for the cases where the system holds the
/// explanation and used to publish the four numbers and say nothing else —
/// see [`DiscrepancyReasonDto`] for the one such case published so far, and
/// for why a missing `reason` means «no cause is known», not «no cause
/// exists».
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DiscrepancyDto {
    pub field: String,
    pub claimed: ClaimValueDto,
    pub observed: ClaimValueDto,
    pub delta: ClaimValueDto,
    /// The proven cause, where there is one. Absent far more often than
    /// present: see the struct's own doc comment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<DiscrepancyReasonDto>,
}

/// Why a discrepancy has the size it has, for the one cause the system can
/// currently prove.
///
/// **One code, deliberately, the same way [`NotComparable`] and
/// [`ReconciliationException`] on the core side each started as one fact the
/// system could state and not a list of hunches.** A second is published when
/// a second cause can be *proved* from what the system already holds, not
/// when one can be suspected from a pattern in a delta — that second kind of
/// guess is exactly the failure `reason` exists to end, and growing this into
/// a list of them would just move the failure behind a code instead of
/// removing it.
///
/// [`NotComparable`]: iaam_core::reconciliation::check::NotComparable
/// [`ReconciliationException`]: iaam_core::reconciliation::check::ReconciliationException
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscrepancyReasonDto {
    OpeningExcludedByDayBoundary,
    FractionalSplitRemainder,
}

impl DiscrepancyReasonDto {
    /// The one published code with the sentence that explains it.
    ///
    /// The code half is taken from the domain, so the contract cannot come to
    /// disagree with what the server can actually prove; only the meaning is
    /// written here — the pattern [`BalancePointDto::VOCABULARY`] uses.
    const VOCABULARY: &'static [(&'static str, &'static str)] = &[
        (
            DiscrepancyReason::OpeningExcludedByDayBoundary.code(),
            "A reconstructed or asserted opening dated the interval's own start date fell inside the interval rather than before it — see `BalancePointDto`'s `opening` entry for the day cut that draws that line — so the opening fold excluded it, and the discrepancy's `delta` is exactly that amount. Named only where `delta` equals the excluded amount exactly: a near miss is a different cause and is left with no `reason` rather than guessed at.",
        ),
        (
            DiscrepancyReason::FractionalSplitRemainder.code(),
            "The observed account position is fractional after a split, even though the asserted quantity agrees. The delta here is the exact fractional remainder.",
        ),
    ];

    /// The code as it appears on the wire.
    #[must_use]
    pub const fn code(self) -> &'static str {
        self.to_domain().code()
    }

    #[must_use]
    pub const fn to_domain(self) -> DiscrepancyReason {
        match self {
            Self::OpeningExcludedByDayBoundary => DiscrepancyReason::OpeningExcludedByDayBoundary,
            Self::FractionalSplitRemainder => DiscrepancyReason::FractionalSplitRemainder,
        }
    }

    #[must_use]
    pub const fn from_domain(reason: DiscrepancyReason) -> Self {
        match reason {
            DiscrepancyReason::OpeningExcludedByDayBoundary => Self::OpeningExcludedByDayBoundary,
            DiscrepancyReason::FractionalSplitRemainder => Self::FractionalSplitRemainder,
        }
    }
}

impl PartialSchema for DiscrepancyReasonDto {
    fn schema() -> RefOr<Schema> {
        described_vocabulary(
            "The discrepancy's proven cause, where the system has one. Absence means no cause is known, not that none exists — most discrepancies are read from `field`, `claimed`, `observed` and `delta` alone.",
            Self::VOCABULARY,
        )
    }
}

impl ToSchema for DiscrepancyReasonDto {}

/// What the observed side of a comparison was folded from.
///
/// **A `discrepant` outcome used to state three numbers and nothing about where
/// the middle one came from.** The owner facing one had no way to ask the system
/// what it had added up: he summed the account's legs by hand over the whole
/// period and spent five iterations guessing why the total did not agree with
/// the system's. The fold was in the system the whole time; only its width was
/// unpublished.
///
/// Present on **every** outcome. A `matched` says how wide the confirmation is —
/// a balance folded over one imported month is not the evidence a balance folded
/// over four years is — and a `not_comparable` needs it most, because `start` is
/// the whole of its reason.
///
/// It carries a count and a window, not the events. Their identities would be an
/// unbounded list on every outcome, and they are already answerable, for exactly
/// this window and account, from the operations listing.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ObservationBasisDto {
    /// How many of the account's events were folded into the observed figure.
    pub events_folded: u64,
    /// The effective date of the earliest one. Null when none was folded — an
    /// opening figure over a journal that begins inside the interval.
    ///
    /// These are the dates actually folded, **not** the interval's boundaries,
    /// which `from` and `to` on the status above already give. A March closing
    /// balance over a journal that begins in February is folded from February,
    /// and naming March would name a window the figure does not come from.
    #[serde(with = "iso_date::option")]
    #[schema(value_type = Option<String>, format = Date)]
    pub folded_from: Option<Date>,
    /// The effective date of the latest one. Null under the same condition.
    #[serde(with = "iso_date::option")]
    #[schema(value_type = Option<String>, format = Date)]
    pub folded_through: Option<Date>,
    /// What the fold began from, as one of four words.
    ///
    /// `asserted` — the journal states what was held before the first movement
    /// folded in, so the figure is a balance. `unasserted` — nothing states it,
    /// so the figure is movement from an unknown start; this is the reason a
    /// balance claim answers `not_comparable`. `no_recorded_movement` — the
    /// journal has never moved this currency or holding, so the claim was
    /// compared against the absence of a record rather than against a sum.
    /// `not_a_balance` — the claim is an interval total, which starts from no
    /// state at all.
    pub start: String,
    /// Which quantity was actually put against the claim.
    ///
    /// `level` — the figure itself. `change_since_stated_balance` — the change
    /// since an earlier balance a source stated, which is comparable even where
    /// `start` is `unasserted`, because the unknown start is in both folds and
    /// cancels out of their difference.
    ///
    /// **Read it before reporting a `matched`.** A matched change says the
    /// movements recorded since that earlier statement account exactly for the
    /// distance to this one; it says nothing about the level, which is still
    /// unknown. A matched change and a matched level are different findings and
    /// must not be reported alike.
    ///
    /// **A `discrepant` change is a discrepancy and not a correction.** The two
    /// stated balances and the movements between them do not join, and which of
    /// the three is wrong is exactly what the outcome does not say. A later
    /// statement does not overwrite an earlier one: what is recorded stays
    /// recorded, and correcting an assertion the journal holds is an explicit
    /// act of the owner's with its own operation.
    pub compared: String,
    /// The date of the stated balance a change is measured from. Null where
    /// `compared` is `level`.
    ///
    /// It narrows the window above rather than replacing it: `folded_from` and
    /// `events_folded` describe the whole fold the observed figure came out of,
    /// and the movements that had to account for the change are the part of it
    /// after this date. Both are stated because both are asked — the first
    /// says how much history the figure rests on, the second what the verdict
    /// is actually about.
    #[serde(with = "iso_date::option")]
    #[schema(value_type = Option<String>, format = Date)]
    pub compared_since: Option<Date>,
}

impl ObservationBasisDto {
    fn from_domain(basis: ObservationBasis) -> Self {
        Self {
            events_folded: basis.folded.events,
            folded_from: basis.folded.first,
            folded_through: basis.folded.last,
            start: basis.start.code().to_owned(),
            compared: basis.compared.code().to_owned(),
            compared_since: basis.compared.since(),
        }
    }
}

/// What one control assertion came to, and the key carrying the rest of it.
///
/// `code` is the verdict and the other three are the detail: at most one of
/// them is present, decided by the verdict, and it is where the answer actually
/// is. A client that reads `code` and stops has the shape of the finding and
/// none of what it is about.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ClaimOutcomeDetailDto {
    /// The verdict, as one of four words: `matched`, `discrepant`,
    /// `not_comparable` or `excepted`.
    ///
    /// **`not_comparable` is not a weaker `discrepant`.**
    /// Only `discrepant` sends the owner looking for an error: it says the
    /// figures disagree and one of them is wrong. The other three assert
    /// nothing about his figures, and reporting them alike hands him work
    /// that does not exist. Each of the four names its own detail key below.
    pub code: String,
    /// The two figures and the distance between them. Present exactly when
    /// `code` is `discrepant`, which is the one verdict that is about a
    /// disagreement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discrepancy: Option<DiscrepancyDto>,
    /// Why no comparison could be made. Present exactly when `code` is
    /// `not_comparable`, as one of `no_journal_coverage`,
    /// `tax_facts_not_recorded` or `opening_not_asserted`.
    ///
    /// **`opening_not_asserted` is not `discrepant`, and the two are opposite
    /// instructions.** The source stated a balance over a fold nothing anchors:
    /// the recorded history begins with a movement and not with a stated
    /// holding, so what was folded is movement over that interval and not a
    /// level, and there is no baseline to hold the claim against.
    ///
    /// **Nothing the owner stated is being contradicted, and it is never
    /// reported to him as an error he made.** A `discrepant` sends him to find
    /// an error; here there is none to find, and it is not a defect he repairs
    /// by restating the balance either — the figure he read out may be exactly
    /// right, and the journal still has nothing to hold it against.
    ///
    /// What lifts it is an opening assertion reaching back to the start of the
    /// recorded history, or the import of the history before it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The difference this system already explains, so that it is not put to
    /// the owner as work. Present exactly when `code` is `excepted`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exception: Option<String>,
}

/// Outcome of one control assertion, with what it was reached from.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ClaimOutcomeDto {
    pub claim: ClaimDto,
    pub outcome: ClaimOutcomeDetailDto,
    /// The fold the outcome's `observed` figure came out of. Always present:
    /// a verdict that does not describe the comparison it is a verdict on is
    /// what sent the owner to add up his own account by hand.
    pub basis: ObservationBasisDto,
}

impl ClaimOutcomeDto {
    pub(crate) fn from_domain(check: &ClaimCheck) -> Self {
        let outcome = match check.outcome {
            ClaimOutcome::Matched => ClaimOutcomeDetailDto {
                code: "matched".to_owned(),
                discrepancy: None,
                reason: None,
                exception: None,
            },
            ClaimOutcome::Discrepant(discrepancy) => ClaimOutcomeDetailDto {
                code: "discrepant".to_owned(),
                discrepancy: Some(DiscrepancyDto {
                    field: discrepancy.field.to_owned(),
                    claimed: claim_value_dto(discrepancy.claimed),
                    observed: claim_value_dto(discrepancy.observed),
                    delta: claim_value_dto(discrepancy.delta),
                    reason: discrepancy.reason.map(DiscrepancyReasonDto::from_domain),
                }),
                reason: None,
                exception: None,
            },
            ClaimOutcome::NotComparable { reason } => ClaimOutcomeDetailDto {
                code: "not_comparable".to_owned(),
                discrepancy: None,
                reason: Some(reason.code().to_owned()),
                exception: None,
            },
            ClaimOutcome::Excepted { exception } => ClaimOutcomeDetailDto {
                code: "excepted".to_owned(),
                discrepancy: None,
                reason: None,
                exception: Some(exception.code().to_owned()),
            },
        };
        Self {
            claim: claim_dto(check.claim),
            outcome,
            basis: ObservationBasisDto::from_domain(check.basis),
        }
    }
}

fn money_text(amount: iaam_core::money::PostedMinor, currency: CurrencyCode) -> String {
    Money::new(amount, currency)
        .to_calc_dec()
        .inner()
        .to_string()
}

fn claim_value_dto(value: ClaimValue) -> ClaimValueDto {
    match value {
        ClaimValue::Money { amount, currency } => ClaimValueDto::Money {
            amount: money_text(amount, currency),
            currency: CurrencyDto::from_domain(currency),
        },
        ClaimValue::Quantity(quantity) => ClaimValueDto::Quantity(quantity.0.inner().to_string()),
    }
}

fn claim_dto(claim: ControlClaim) -> ClaimDto {
    match claim {
        ControlClaim::CashBalance {
            currency,
            amount,
            at,
        } => ClaimDto::CashBalance {
            currency: CurrencyDto::from_domain(currency),
            at: at.code().to_owned(),
            claimed: claim_value_dto(ClaimValue::Money { amount, currency }),
        },
        ControlClaim::PositionQuantity {
            instrument,
            quantity,
            at,
        } => ClaimDto::PositionQuantity {
            instrument: instrument.inner(),
            at: at.code().to_owned(),
            claimed: claim_value_dto(ClaimValue::Quantity(quantity)),
        },
        ControlClaim::CashTurnover {
            currency,
            debit,
            credit,
        } => ClaimDto::CashTurnover {
            currency: CurrencyDto::from_domain(currency),
            debit: money_text(debit, currency),
            credit: money_text(credit, currency),
        },
        ControlClaim::FeesTotal { currency, amount } => ClaimDto::FeesTotal {
            currency: CurrencyDto::from_domain(currency),
            claimed: claim_value_dto(ClaimValue::Money { amount, currency }),
        },
        ControlClaim::IncomeTotal { currency, amount } => ClaimDto::IncomeTotal {
            currency: CurrencyDto::from_domain(currency),
            claimed: claim_value_dto(ClaimValue::Money { amount, currency }),
        },
        ControlClaim::TaxWithheldTotal { currency, amount } => ClaimDto::TaxWithheldTotal {
            currency: CurrencyDto::from_domain(currency),
            claimed: claim_value_dto(ClaimValue::Money { amount, currency }),
        },
    }
}

/// A refused row preserved in a coverage-gap projection.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RefusedRowDto {
    pub source: Uuid,
    pub row: RowNameDto,
    pub dimensions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RowNameDto {
    Given(String),
    Fingerprint(String),
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct TaintDto {
    pub account: Uuid,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub from: Date,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub to: Date,
    pub source: Uuid,
    pub parser_version: String,
    pub dimensions: Vec<String>,
    pub refused: u32,
    pub rows: Vec<RefusedRowDto>,
}

impl TaintDto {
    pub(crate) fn from_domain(taint: &Taint) -> Self {
        Self {
            account: taint.account.inner(),
            from: taint.period.from,
            to: taint.period.to,
            source: taint.source.inner(),
            parser_version: taint.parser_version.0.clone(),
            dimensions: taint
                .dimensions
                .iter()
                .map(|dimension| dimension.code().to_owned())
                .collect(),
            refused: taint.refused,
            rows: taint.rows.iter().map(refused_row_dto).collect(),
        }
    }
}

fn refused_row_dto(row: &RefusedRow) -> RefusedRowDto {
    let row_name = match &row.key.row {
        RowName::Given(value) => RowNameDto::Given(value.clone()),
        RowName::Fingerprint(value) => RowNameDto::Fingerprint(value.clone()),
    };
    RefusedRowDto {
        source: row.key.source.inner(),
        row: row_name,
        dimensions: row
            .dimensions
            .iter()
            .map(|dimension| dimension.code().to_owned())
            .collect(),
    }
}

/// Account reconciliation status for an interval.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ReconciliationStatusDto {
    pub account: Uuid,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub from: Date,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub to: Date,
    pub dimensions: Vec<DimensionStatusDto>,
    pub evidence: Vec<EvidenceDto>,
    pub outcomes: Vec<ClaimOutcomeDto>,
    pub taints: Vec<TaintDto>,
}

/// What recording an owner-stated balance wrote, and the statuses it changed.
///
/// An object rather than the bare array of statuses this route used to answer
/// with, under `docs/api/conventions.md` §1: whether the claim reached the
/// journal or was already held there is a fact about the whole write, and no
/// status row can carry it. A status is about a dimension over a period, and it
/// reads the same whether this call inserted the claim, found it already
/// written, or recorded nothing at all.
///
/// The blindness that fact hid is on record. A colliding idempotency key made a
/// closing claim deduplicate against an opening one; the closing figure never
/// reached the journal, and the response was a list of statuses with a
/// `200 OK` — which is what it would have been had the claim been written. The
/// key names the claim now, so that collision cannot recur; publishing the
/// verdicts is the other half, because a caller that cannot tell `inserted`
/// from `duplicate` cannot detect the next collision either.
///
/// `duplicate` is not a failure. Restating a claim already stated is one fact,
/// not two, and answering an honest resubmission with an error would push a
/// client towards varying its `source_hash` until something changed — the
/// opposite of what deduplication is for. The verdict is published so the
/// client knows which happened, not so it can treat one as a refusal.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct OwnerBalanceOutcomeDto {
    /// One entry per claim the request stated, in the order the request stated
    /// them: `cash` first where it was given, then `positions` in the order
    /// they were sent.
    ///
    /// The caller composed the batch, so the position ties each verdict back to
    /// the claim it answers — the same reasoning that makes every other batch
    /// response a list in the caller's own order.
    ///
    /// `control_assertions` and not `recorded`, and the same type
    /// [`ImportCommitDto::control_assertions`] uses, because it is the same
    /// thing: the control-assertion events a write produced or found already
    /// written. `SyncOutcomeDto.recorded` is a list of [`VerdictDto`], and one
    /// word standing for two item shapes is a word a client reads wrong once.
    pub control_assertions: Vec<RecordedEventDto>,
    /// The reconciliation statuses for the account and period, as they stand
    /// after the write.
    pub statuses: Vec<ReconciliationStatusDto>,
}

/// Reconciliation statuses and every effective coverage gap in the requested range.
///
/// Three lists, in `statuses`, `gaps` and `actions`, and none of them is a
/// property of another's rows: a status is one dimension over one period, a
/// gap is a stretch of the same period this instance could not read at all,
/// and an action is outstanding work — none can be folded into either of the
/// other two without asserting something about it that is not true.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ReconciliationResponseDto {
    /// One status per account, dimension and period covered by the request.
    pub statuses: Vec<ReconciliationStatusDto>,
    /// One entry per coverage gap this instance could not evaluate — refused
    /// rows and what would have to be resolved before they could be read.
    pub gaps: Vec<TaintDto>,
    /// What these statuses and gaps leave outstanding, bound to the account and
    /// range that were asked for. Always present, empty included.
    pub actions: Vec<ActionDto>,
}

/// Owner category in the living reference list.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CategoryDto {
    pub id: Uuid,
    pub group: Uuid,
    /// The owner's own word for what the money was for. His register rather
    /// than a vocabulary of ours, and the string a figure is read out to him
    /// under — never the identifier beside it.
    ///
    /// **A category and a contour answer different questions over the same
    /// journal.** A contour says whose money is in the figures; a category says
    /// what that money was for. Neither substitutes for the other: a category
    /// is never a statement about whether an account is his, and a contour's
    /// membership is never a statement about what a row was spent on.
    /// Confusing the two is the mistake the pair exists to keep apart.
    pub title: String,
    pub retired_at: Option<String>,
}

impl CategoryDto {
    #[must_use]
    pub fn from_port(category: CategoryView) -> Self {
        Self {
            id: category.id.inner(),
            group: category.group.inner(),
            title: category.title,
            retired_at: category.retired_at,
        }
    }
}

/// The exact matcher shapes accepted by category-rule create and preview.
///
/// The externally tagged representation keeps the JSON key identical to the
/// stored matcher:
/// `{"row":"..."}`, `{"source_category":"..."}`,
/// `{"description_equals":"..."}`, `{"description_starts_with":"..."}`, or
/// `{"description_contains":"..."}`.
/// **The rename is not cosmetic.** `Serialize` and `Deserialize` below are
/// written by hand and spell the key in snake case; `ToSchema` derives the
/// published name from the Rust identifier, so without this the contract said
/// `DescriptionEquals` while the route accepted only `description_equals`, and
/// a client generated from the schema sent what the server refuses. The prose
/// above was right and the schema beside it was not, which is the worse way
/// round: a reader believes the machine-readable half.
#[derive(Debug, Clone, ToSchema)]
#[schema(rename_all = "snake_case")]
pub enum CategoryMatcherDto {
    Row(String),
    SourceCategory(String),
    DescriptionEquals(String),
    DescriptionStartsWith(String),
    DescriptionContains(String),
}

impl Serialize for CategoryMatcherDto {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut object = serializer.serialize_map(Some(1))?;
        match self {
            Self::Row(value) => object.serialize_entry("row", value)?,
            Self::SourceCategory(value) => object.serialize_entry("source_category", value)?,
            Self::DescriptionEquals(value) => {
                object.serialize_entry("description_equals", value)?;
            }
            Self::DescriptionStartsWith(value) => {
                object.serialize_entry("description_starts_with", value)?;
            }
            Self::DescriptionContains(value) => {
                object.serialize_entry("description_contains", value)?;
            }
        }
        object.end()
    }
}

impl<'de> Deserialize<'de> for CategoryMatcherDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        let Some(object) = value.as_object() else {
            return Err(de::Error::custom(
                "invalid type, expected a category matcher object",
            ));
        };
        if object.len() != 1 {
            return Err(de::Error::custom(
                "invalid value, expected one of `row`, `source_category`, `description_equals`, `description_starts_with`, `description_contains`",
            ));
        }
        let (kind, value) = object
            .iter()
            .next()
            .expect("a non-empty object has a matcher entry");
        let value = value
            .as_str()
            .ok_or_else(|| de::Error::custom("invalid value, expected a string matcher value"))?;
        match kind.as_str() {
            "row" => Ok(Self::Row(value.to_owned())),
            "source_category" => Ok(Self::SourceCategory(value.to_owned())),
            "description_equals" => Ok(Self::DescriptionEquals(value.to_owned())),
            "description_starts_with" => Ok(Self::DescriptionStartsWith(value.to_owned())),
            "description_contains" => Ok(Self::DescriptionContains(value.to_owned())),
            _ => Err(de::Error::custom(
                "invalid value, expected one of `row`, `source_category`, `description_equals`, `description_starts_with`, `description_contains`",
            )),
        }
    }
}

impl CategoryMatcherDto {
    /// The store's [`CategoryMatcher`] (spec §4.6 typed columns), in the
    /// wire's own externally tagged shape.
    ///
    /// `Description` collapses to `DescriptionContains` under
    /// [`DescriptionMatchMode::Contains`], matching [`CategoryMatcher`]'s own
    /// note that `DescriptionContains` is the legacy stored form of exactly
    /// that mode: the two variants mean the same thing, so the wire publishes
    /// one shape for both rather than a distinction nothing acts on.
    #[must_use]
    pub fn from_domain(matcher: &CategoryMatcher) -> Self {
        match matcher {
            CategoryMatcher::Row { key } => Self::Row(key.clone()),
            CategoryMatcher::SourceCategory { value } => Self::SourceCategory(value.clone()),
            CategoryMatcher::DescriptionContains { text } => {
                Self::DescriptionContains(text.clone())
            }
            CategoryMatcher::Description {
                text,
                mode: DescriptionMatchMode::Equals,
            } => Self::DescriptionEquals(text.clone()),
            CategoryMatcher::Description {
                text,
                mode: DescriptionMatchMode::StartsWith,
            } => Self::DescriptionStartsWith(text.clone()),
            CategoryMatcher::Description {
                text,
                mode: DescriptionMatchMode::Contains,
            } => Self::DescriptionContains(text.clone()),
        }
    }
}

/// Owner category rule.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CategoryRuleDto {
    pub id: Uuid,
    pub version: u32,
    pub matcher: CategoryMatcherDto,
    pub category: Uuid,
    #[serde(with = "iso_date::option")]
    #[schema(value_type = Option<String>, format = Date)]
    pub valid_from: Option<Date>,
    #[serde(with = "iso_date::option")]
    #[schema(value_type = Option<String>, format = Date)]
    pub valid_to: Option<Date>,
    pub created_at: String,
    pub retired_at: Option<String>,
    pub replaces: Option<Uuid>,
}

impl CategoryRuleDto {
    #[must_use]
    pub fn from_port(rule: CategoryRuleView) -> Self {
        Self {
            id: rule.id.inner(),
            version: rule.version,
            matcher: CategoryMatcherDto::from_domain(&rule.matcher),
            category: rule.category.inner(),
            valid_from: rule.valid_from,
            valid_to: rule.valid_to,
            created_at: rule.created_at,
            retired_at: rule.retired_at,
            replaces: rule.replaces.map(|id| id.inner()),
        }
    }
}

/// A new category group.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct CategoryGroupRequest {
    pub title: String,
    /// Whether the group holds income categories. Income is the same list with
    /// a flag, not a second mechanism: cashback and interest on a balance are
    /// the owner's categories exactly as groceries are.
    #[serde(default)]
    pub is_income: bool,
}

/// A category group, active or retired.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CategoryGroupDto {
    pub id: Uuid,
    pub title: String,
    pub retired_at: Option<String>,
    pub is_income: bool,
}

/// Request to create a category under an existing group.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct CategoryRequest {
    pub group: Uuid,
    pub title: String,
}

/// Category matcher and validity interval for a new rule.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct CategoryRuleRequest {
    /// One of the five externally tagged matcher shapes in
    /// [`CategoryMatcherDto`].
    pub matcher: CategoryMatcherDto,
    pub category: Uuid,
    #[serde(default, with = "iso_date::option")]
    #[schema(value_type = Option<String>, format = Date)]
    pub valid_from: Option<Date>,
    #[serde(default, with = "iso_date::option")]
    #[schema(value_type = Option<String>, format = Date)]
    pub valid_to: Option<Date>,
    #[serde(default)]
    pub replaces: Option<Uuid>,
}

/// Several independent category-rule creates in one request.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct CategoryRuleBatchRequest {
    pub rules: Vec<CategoryRuleRequest>,
}

/// The rows and monthly movements caused by a proposed category rule.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CategoryRuleImpactDto {
    /// Each affected event before the monthly aggregates below.
    pub preview_rows: Vec<CategoryPreviewRowDto>,
    /// The movements the proposed rule causes, month by month.
    ///
    /// **Everything a category rule can move is in this list.** Changing only a
    /// category assignment cannot change the return: not what was contributed,
    /// not what was withdrawn, not the contour's value, not `xirr_pre_tax`.
    /// Those are computed from the kind of each event, the accounts it touched
    /// and the contour's membership, and no category, category group or income
    /// flag enters any of them. So this list is the whole of what the owner is
    /// agreeing to, and it is put to him as money moving from one of his
    /// explanations to another.
    ///
    /// Say it to him in those words, because the neighbouring sentence is
    /// false. Changing an event's kind, the accounts it touches, or the
    /// contour's membership does change all of them — a row moved from a
    /// payment out to a transfer is a different fact, not a different
    /// explanation of the same one. No rule performs that change, and it is not
    /// asked for here: it goes back through the channel the fact arrived by.
    pub months: Vec<MonthlyImpactDto>,
}
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CategoryPreviewRowDto {
    pub row_key: Option<String>,
    pub from: Option<Uuid>,
    pub to: Uuid,
    pub amount: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct MonthlyImpactDto {
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub month: Date,
    pub moved: Vec<CategoryMoveDto>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CategoryMoveDto {
    pub from: Option<Uuid>,
    pub to: Uuid,
    pub amount: String,
    /// How many events folded into this one `(month, from, to, currency)`
    /// group. A real count and not a duplicate: the events themselves are
    /// not published per group anywhere in this response, only their sum in
    /// `amount`, so a caller cannot recover this figure by counting a list
    /// the way it could `CategoryRuleImpactDto.preview_rows`'s own length
    /// (§1.4b). Named `row_count` rather than `rows` for the reason
    /// [`ImportSessionContentsDto::row_count`] gives: a plural noun beside a
    /// count reads as a list.
    pub row_count: u64,
}

impl CategoryRuleImpactDto {
    #[must_use]
    pub fn from_domain(impact: CategoryRuleImpact) -> Self {
        Self {
            preview_rows: impact
                .preview_rows
                .into_iter()
                .map(CategoryPreviewRowDto::from_domain)
                .collect(),
            months: impact
                .months
                .into_iter()
                .map(MonthlyImpactDto::from_domain)
                .collect(),
        }
    }
}
impl CategoryPreviewRowDto {
    fn from_domain(row: CategoryPreviewRow) -> Self {
        Self {
            row_key: row.row_key,
            from: row.from.map(|id| id.inner()),
            to: row.to.inner(),
            amount: row.amount.to_calc_dec().inner().to_string(),
        }
    }
}

impl MonthlyImpactDto {
    fn from_domain(month: MonthlyImpact) -> Self {
        Self {
            month: month.month,
            moved: month
                .moved
                .into_iter()
                .map(CategoryMoveDto::from_domain)
                .collect(),
        }
    }
}

impl CategoryMoveDto {
    fn from_domain(movement: CategoryMove) -> Self {
        Self {
            from: movement.from.map(|id| id.inner()),
            to: movement.to.inner(),
            amount: movement.amount.to_calc_dec().inner().to_string(),
            row_count: movement.rows,
        }
    }
}

/// Cash balance stated by the owner.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct OwnerCashDto {
    pub currency: CurrencyDto,
    pub amount: String,
}

/// Position stated by the owner.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct OwnerPositionDto {
    pub instrument: Uuid,
    pub quantity: String,
}

/// Which end of the interval a balance assertion is about. A separate type
/// because the core's `BalancePoint` knows nothing about OpenAPI and should not.
///
/// The two values are the whole domain, and the field used to be a bare
/// `String`: a caller that wanted the start of the interval had `open`,
/// `start`, `begin` and `opening` to choose from, and learned which one the
/// route meant by being refused. Enumerating them in the contract is the point.
///
/// This matters more than it did while the field was only ever written by hand:
/// the action queue presets it at both points, so the value is something a
/// caller reads out of an action and sends back, and an action whose preset the
/// contract cannot explain is an action the caller has to guess at.
///
/// Each point is explained in [`BalancePointDto::VOCABULARY`] rather than in a
/// doc comment per variant, for the reason [`AliasNamespaceDto`] gives: utoipa
/// renders a unit-variant enum as a bare list of strings and discards those
/// comments. The published schema is a `oneOf` built by
/// `vocabulary::described_vocabulary`, the same shape the verdict, refusal,
/// data-quality and namespace codes are published in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BalancePointDto {
    Opening,
    Closing,
}

impl BalancePointDto {
    /// Both points with the sentence that explains each, in declaration order.
    ///
    /// The code half is taken from the domain, so the contract cannot come to
    /// disagree with what the server accepts; only the meaning is written here.
    ///
    /// The two sentences are the ones a caller most needs, and they are what a
    /// single sentence for the whole field cannot carry: the difference between
    /// the two points is not a spelling but a question of whether the interval's
    /// own events are inside the figure or outside it.
    const VOCABULARY: &'static [(&'static str, &'static str)] = &[
        (
            BalancePoint::Opening.code(),
            "The opening balance: the state before the interval's start date. The cut is a day, not an event order — an operation dated the same day the interval starts, including a reconstructed opening (`opening_cash` or `opening_position`) recorded that day, falls within the interval and is excluded from this figure; only an event dated strictly earlier than the start date is counted in it. This is why a reconstructed opening recorded on the same date as an opening assertion still leaves the assertion short by exactly that amount. Without it, the figure a report shows for the interval is a movement over the interval and not a balance at all, because the sum starts from zero rather than from what was there.",
        ),
        (
            BalancePoint::Closing.code(),
            "The closing balance: the state including the last event in the interval. This is the figure a statement prints at the foot of the period, and the one the interval's own reconciliation is compared against.",
        ),
    ];

    /// The code as it appears on the wire.
    #[must_use]
    pub const fn code(self) -> &'static str {
        self.to_domain().code()
    }

    #[must_use]
    pub const fn to_domain(self) -> BalancePoint {
        match self {
            Self::Opening => BalancePoint::Opening,
            Self::Closing => BalancePoint::Closing,
        }
    }

    #[must_use]
    pub const fn from_domain(point: BalancePoint) -> Self {
        match point {
            BalancePoint::Opening => Self::Opening,
            BalancePoint::Closing => Self::Closing,
        }
    }
}

impl PartialSchema for BalancePointDto {
    fn schema() -> RefOr<Schema> {
        described_vocabulary(
            "Which end of the interval the assertion is about. The two points are not interchangeable: an opening figure states what was there before the interval began, a closing one states what was there after it ended, and there is no third answer. When the value comes from an action's preset it is sent back exactly as it was read.",
            Self::VOCABULARY,
        )
    }
}

impl ToSchema for BalancePointDto {}

/// Owner's response to a control balance request.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct OwnerBalanceRequest {
    pub account: Uuid,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub from: Date,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub to: Date,
    /// Which end of the interval the assertion is about. Sent back unchanged
    /// when it was read from an action's preset.
    pub at: BalancePointDto,
    #[serde(default)]
    pub cash: Option<OwnerCashDto>,
    #[serde(default)]
    pub positions: Vec<OwnerPositionDto>,
    #[serde(default)]
    pub source_hash: Option<String>,
}

/// What a classification rule tests a row against.
///
/// An object, on the way in and on the way out, and it used to be neither: the
/// rule routes took and returned a **string containing** this JSON. A string is
/// the one shape an LLM client cannot infer, because inference is copying the
/// shape it just read, and a structure smuggled through a string reads as an
/// opaque token rather than as the fields it may set.
///
/// Every member is optional and every one of them narrows: a matcher stating
/// nothing matches nothing, by construction in
/// [`iaam_app::ingest::classification::RuleMatcher::asks_nothing`]. It is
/// accepted rather than refused here, because that refusal belongs to the
/// classifier and not to the transport, and duplicating it would make two places
/// decide what an empty rule means.
///
/// Present members are joined with **and**: a matcher naming a category and a
/// counterparty matches a row that prints both. That is how a condition written
/// on a value out of one institution's vocabulary is narrowed so it cannot
/// reach another institution's rows.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct RuleMatcherDto {
    /// The counterparty the source printed, matched exactly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counterparty_account: Option<String>,
    /// A case-insensitive substring of the payment purpose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_contains: Option<String>,
    /// The word the source used for the operation, matched exactly.
    ///
    /// What the operation **was** — the cell an institution fills with its own
    /// word for a transfer or a card payment. Sent as `source_kind` on an
    /// operation and as `kind` here, which is what every stored rule has always
    /// called it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The category the source filed the row under, matched exactly.
    ///
    /// What the operation was **for**, and a different field from `kind` beside
    /// it — the same distinction `source_kind` and `source_category` draw on an
    /// operation, and the same string `source_category` carries there. A rule
    /// written on one does not fire on the other.
    ///
    /// It is the same value a **category** rule matches with its
    /// `source_category` matcher, and the two rules decide different things: a
    /// category rule files the row under one of the owner's categories, and this
    /// one says what the row is — a fee, income, a movement between his own
    /// accounts.
    ///
    /// A rule written on it is tested only against facts recorded at schema
    /// version 14 or above. Below that the observation path wrote the operation
    /// word into this field, and the two cannot be told apart afterwards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_category: Option<String>,
    /// The category **you** filed the row under at the source, matched exactly.
    ///
    /// A different field from `source_category` beside it, and the difference is
    /// whose decision it is: that one is the institution's own word for what the
    /// movement was for, this one is a decision you took in the institution's
    /// app which the export prints back. A rule written on one does not fire on
    /// the other.
    ///
    /// It is the strongest evidence a statement carries about what a row was,
    /// because it is already yours — and it is still only a condition. What a
    /// word of yours at your bank is called here is a question answered once,
    /// and this is the field a rule carrying that answer tests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_category: Option<String>,
    /// The standardised code the source printed for the row, matched exactly.
    ///
    /// The one condition here that is not written in a vocabulary one
    /// institution controls: the code is assigned by the payment network, so a
    /// rule written on it goes on holding at another bank, where a rule written
    /// on an institution's own category holds until that institution renames
    /// something.
    ///
    /// Matched as text, never as a number — it is an identifier printed with
    /// leading zeros. A row the source printed no code for matches no condition
    /// on it: the source assigns none to rows that are not a purchase from a
    /// merchant, and such a row is read all the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_code: Option<String>,
    /// The direction the source stated for the row, matched exactly. This is
    /// row evidence: it is never inferred from the classification outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub movement: Option<Movement>,
}

impl RuleMatcherDto {
    #[must_use]
    pub fn from_domain(matcher: &RuleMatcher) -> Self {
        Self {
            counterparty_account: matcher.counterparty_account.clone(),
            description_contains: matcher.description_contains.clone(),
            kind: matcher.kind.clone(),
            source_category: matcher.source_category.clone(),
            owner_category: matcher.owner_category.clone(),
            source_code: matcher.source_code.clone(),
            movement: matcher.movement,
        }
    }

    #[must_use]
    pub fn to_domain(&self) -> RuleMatcher {
        RuleMatcher {
            counterparty_account: self.counterparty_account.clone(),
            description_contains: self.description_contains.clone(),
            kind: self.kind.clone(),
            source_category: self.source_category.clone(),
            owner_category: self.owner_category.clone(),
            source_code: self.source_code.clone(),
            movement: self.movement,
        }
    }
}

/// Classification rule.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ClassificationRuleDto {
    pub id: Uuid,
    pub version: u64,
    pub matcher: RuleMatcherDto,
    pub outcome: ClassifiedAsDto,
    pub created_at: String,
    pub retired_at: Option<String>,
    pub replaces: Option<Uuid>,
}

impl ClassificationRuleDto {
    /// A stored rule, rendered in the two shapes it may be written in.
    ///
    /// The port already carries `RuleMatcher` and `Classification` (spec §4.6
    /// typed columns, not JSON), so this can no longer fail on the rule's own
    /// content — the `Result` stays because [`rule_from_view`] is the one
    /// reader shared with the classifier, and this route uses it rather than a
    /// second one of its own, so a listing and a recomputation can never read
    /// one stored rule two different ways.
    pub fn from_port(rule: ClassificationRuleView) -> Result<Self, AppError> {
        let id = rule.id;
        let created_at = rule.created_at.clone();
        let retired_at = rule.retired_at.clone();
        let replaces = rule.replaces;
        let parsed = rule_from_view(rule)?;
        Ok(Self {
            id,
            version: u64::from(parsed.version),
            matcher: RuleMatcherDto::from_domain(&parsed.matcher),
            outcome: ClassifiedAsDto::from_domain(classified_as(parsed.outcome)),
            created_at,
            retired_at,
            replaces,
        })
    }
}

/// A classification named in the vocabulary a rule outcome uses.
///
/// Deserialised as well as serialised, and used for both halves of a rule's
/// outcome: what `POST /v1/classification-rules` accepts and what the listing
/// prints are one type, so what a client reads is what it may send back. It is
/// also what a recomputation plan names an event's `was` and `becomes` with —
/// deliberately, because the plan must speak the vocabulary the owner writes
/// rules in or it names a decision he cannot restate as a rule.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ClassifiedAsDto {
    /// `internal_transfer`, `external_flow`, `refund`, `income` or `fee`.
    pub kind: String,
    /// Receiving account, for `internal_transfer` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<Uuid>,
    /// Fee origin, for `fee` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// The earning named, for `income` only: `coupon`, `dividend` or
    /// `deposit_interest`.
    ///
    /// Optional on `income` itself, and its absence there is a decision rather
    /// than a gap: the rule says the rows it matches are income of a kind nobody
    /// stated (§4.9). A rule that omits it therefore *proposes correcting* an
    /// already-recorded coupon it matches down to income of no stated kind —
    /// read the plan the rule route returns before applying it. Refused on every
    /// other outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub income_kind: Option<String>,
}

impl ClassifiedAsDto {
    fn from_domain(classification: ClassifiedAs) -> Self {
        Self {
            kind: classification.kind.to_owned(),
            to: classification.to.map(|account| account.inner()),
            origin: classification.origin.map(str::to_owned),
            income_kind: classification.income_kind.map(str::to_owned),
        }
    }

    /// The classification these three words name.
    ///
    /// Read by the application's own vocabulary reader, the one that reads a
    /// stored rule, so a word this route accepts is a word the classifier can
    /// act on. A second reader here would admit `fee` with an origin the
    /// classifier refuses, and the rule would be written and lost in one call.
    pub fn to_domain(&self) -> Result<Classification, AppError> {
        outcome_from(
            &self.kind,
            self.to.map(|account| account.to_string()).as_deref(),
            self.origin.as_deref(),
            self.income_kind.as_deref(),
        )
    }
}

/// Why one planned correction cannot be constructed yet.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PlannedCorrectionRefusalDto {
    pub field: String,
    pub expected: String,
    pub actual: String,
}

impl PlannedCorrectionRefusalDto {
    fn from_domain(refusal: PlannedCorrectionRefusal) -> Self {
        Self {
            field: refusal.field,
            expected: refusal.expected,
            actual: refusal.actual,
        }
    }
}

/// One event a rule change requires correcting.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PlannedCorrectionDto {
    pub event: Uuid,
    pub was: ClassifiedAsDto,
    pub becomes: ClassifiedAsDto,
    /// Present when the plan can name the desired classification but cannot
    /// construct the append-only facts for this historical row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refusal: Option<PlannedCorrectionRefusalDto>,
}

impl PlannedCorrectionDto {
    fn from_domain(correction: PlannedCorrection) -> Self {
        Self {
            event: correction.event.inner(),
            was: ClassifiedAsDto::from_domain(correction.was),
            becomes: ClassifiedAsDto::from_domain(correction.becomes),
            refusal: correction
                .refusal
                .map(PlannedCorrectionRefusalDto::from_domain),
        }
    }
}

/// What a rule change would correct, and the fact that it has not been applied.
///
/// `applied: false` is stated rather than implied: an empty `corrections` list
/// and a list nobody acted on look the same to a client that has to guess.
/// Applying is a separate, acknowledged act — `POST /v1/corrections`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RecomputePlanDto {
    pub applied: bool,
    /// One entry per event the rule change requires correcting, each naming
    /// what it was classified as and what it becomes.
    pub corrections: Vec<PlannedCorrectionDto>,
    /// The accounts and figures the acknowledged correction will affect.
    pub preview: ImportCorrectionPreviewDto,
}

impl RecomputePlanDto {
    #[must_use]
    pub fn from_domain(plan: RecomputePlan) -> Self {
        let preview = plan.preview;
        Self {
            applied: false,
            corrections: plan
                .corrections
                .into_iter()
                .map(PlannedCorrectionDto::from_domain)
                .collect(),
            preview: ImportCorrectionPreviewDto {
                from: preview.from,
                to: preview.to,
                accounts: preview
                    .accounts
                    .into_iter()
                    .map(|account| ImportCorrectionAccountDto {
                        account: account.account.inner(),
                        facts: account.facts,
                        figures: account
                            .figures
                            .into_iter()
                            .map(|figure| ImportCorrectionFigureDto {
                                currency: CurrencyDto::from_domain(figure.currency),
                                before: decimal_amount(figure.before),
                                after: decimal_amount(figure.after),
                            })
                            .collect(),
                    })
                    .collect(),
            },
        }
    }
}

/// A stored rule together with the history its arrival or retirement corrects.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ClassificationRuleChangeDto {
    #[serde(flatten)]
    pub rule: ClassificationRuleDto,
    pub plan: RecomputePlanDto,
}

impl ClassificationRuleChangeDto {
    pub fn from_domain(change: RuleChange) -> Result<Self, AppError> {
        Ok(Self {
            rule: ClassificationRuleDto::from_port(change.rule)?,
            plan: RecomputePlanDto::from_domain(change.plan),
        })
    }
}

/// Request to create or update a rule.
///
/// `matcher` and `outcome` are the objects the listing prints, not strings
/// containing them. That is the whole of iaam-gpo3: a field whose read form
/// does not round-trip as its write form is the one thing an LLM client cannot
/// infer, because inference is copying the shape it just saw.
///
/// Serialised as well as deserialised, because it is also what a session
/// publishes as the rule an answer *would* have generalised into — see
/// [`QuestionGeneralisationDto`]. Publishing the request type itself, rather
/// than a look-alike beside it, is the same decision `matcher` and `outcome`
/// being objects was: what the owner reads is what he may send back, and a
/// second type would be the one that drifts.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ClassificationRuleRequest {
    pub matcher: RuleMatcherDto,
    pub outcome: ClassifiedAsDto,
    /// The rule this one supersedes. Never set on a proposal: a rule that would
    /// have been written for one answer replaces nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<Uuid>,
}

/// Several independent classification-rule creates in one request.
///
/// The same wrapper [`CategoryRuleBatchRequest`] uses beside it: `POST
/// /v1/category-rules/batch` already carries several proposals as `rules`, and
/// a caller restoring both kinds of rule set should not have to learn a second
/// shape for the same idea.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct ClassificationRuleBatchRequest {
    pub rules: Vec<ClassificationRuleRequest>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct BrokerSyncRequest {
    pub account: Uuid,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub from: Date,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub to: Date,
}

/// Why a broker synchronisation withheld control assertions.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AssertionsWithheldDto {
    pub code: String,
    #[serde(with = "iso_date::option", skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = Date)]
    pub as_of: Option<Date>,
}

/// Broker channel synchronisation result.
///
/// `recorded` carries the rows, one verdict per operation the sync attempted
/// to write. `duplicates`, `possible_duplicates` and `assertions` are counts
/// over that same list rather than a second list, because a client holding
/// `recorded` can already count them by verdict code; they are published only
/// as a convenience and never disagree with it. `assertions_withheld` and
/// `actions` are facts about the run as a whole that no one verdict states.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct SyncOutcomeDto {
    /// One verdict per operation this synchronisation attempted to record, in
    /// the order the broker channel returned them.
    pub recorded: Vec<VerdictDto>,
    pub duplicates: usize,
    pub possible_duplicates: usize,
    /// Rows this synchronisation set aside with a reason instead of
    /// recording — a count over `recorded` (codes `rejected` and
    /// `quarantined`), published for the caller that asks "how much did not
    /// come through" before reading the rows.
    pub set_aside: usize,
    pub assertions: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assertions_withheld: Option<AssertionsWithheldDto>,
    /// True when this synchronisation recorded the binding itself: no binding
    /// stood, the access saw exactly one account, and it was taken. The
    /// binding's number is read through the account's own broker-binding
    /// route, not repeated here.
    pub binding_recorded: bool,
    /// What this synchronisation's own verdicts leave outstanding. Always
    /// present, empty included.
    pub actions: Vec<ActionDto>,
}

impl SyncOutcomeDto {
    #[must_use]
    pub fn from_domain(outcome: iaam_app::sync::SyncOutcome, actions: Vec<ActionDto>) -> Self {
        Self {
            recorded: outcome
                .recorded
                .iter()
                .enumerate()
                .map(|(row, verdict)| VerdictDto::from_domain(row + 1, verdict))
                .collect(),
            duplicates: outcome.duplicates,
            possible_duplicates: outcome.possible_duplicates,
            set_aside: outcome.set_aside,
            assertions: outcome.assertions,
            assertions_withheld: outcome.assertions_withheld.map(|withheld| match withheld {
                iaam_app::sync::AssertionsWithheld::PortfolioDescribesAnotherDay { as_of } => {
                    AssertionsWithheldDto {
                        code: withheld.code().to_owned(),
                        as_of: Some(as_of),
                    }
                }
                iaam_app::sync::AssertionsWithheld::PortfolioObservationNotClosing { as_of } => {
                    AssertionsWithheldDto {
                        code: withheld.code().to_owned(),
                        as_of,
                    }
                }
            }),
            binding_recorded: outcome.binding_recorded,
            actions,
        }
    }
}
/// Instrument catalogue entry.
///
/// The alias's `source` field is deliberately absent here: the catalogue is global
/// and readable by everyone, while `SourceId` points to a particular owner's
/// document (§14).
#[derive(Debug, Serialize, ToSchema)]
pub struct InstrumentDto {
    pub id: String,
    /// `null` — no kind is set; such an instrument is assessed
    /// as incomplete (§4.9, §5.4).
    pub kind: Option<String>,
    pub symbol: String,
    pub title: String,
    /// The currency the paper is denominated in — the first of three, and not
    /// interchangeable with the other two.
    ///
    /// **This, `settlement_currency` and `quote_currency` answer three
    /// different questions**, and on a replacement bond they diverge: the paper
    /// is denominated in one currency, settled in another and quoted in a
    /// third. There is no «the instrument's currency», and a caller that treats
    /// any one of them as such states a holding in money the owner never held.
    ///
    /// The report currency is not among them. It is a property of the report,
    /// chosen when the report is asked for, and no field of an instrument
    /// answers it.
    pub denomination_currency: String,
    /// The currency the money actually moves in — what is paid for the paper
    /// and what comes back from it.
    ///
    /// It is not the currency the paper is denominated in. On a replacement
    /// bond an obligation written in one currency is discharged in another,
    /// and neither of those two is what the board quotes. A caller that takes
    /// a settled sum for `denomination_currency` names money that never moved.
    pub settlement_currency: String,
    /// The money a board's number is a number of — the currency a price for
    /// this paper is quoted in.
    ///
    /// It is neither the currency the paper is denominated in nor the one it
    /// settles in: on some papers all three are different currencies at once.
    /// A quotation read as though it stood in either sibling states the
    /// position in money nobody quoted it in.
    pub quote_currency: String,
    pub metadata: Option<InstrumentMetadataDto>,
    /// Broker-reported trading block. This is not an owner-editable classification.
    pub blocked_tca_flag: bool,
}

/// Broker trading details, with missing values left unknown.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct InstrumentMetadataDto {
    pub mic: Option<String>,
    pub board: Option<String>,
    pub lot: Option<u32>,
    pub price_decimals: Option<u8>,
}

/// The instrument catalogue response.
///
/// `instruments` contains exactly the requested identifiers when `ids` is
/// supplied; `missing` names the requested identifiers that were not in the
/// catalogue. Missing identifiers are disclosed rather than turning a set
/// lookup into a 404, because one absent holding must not hide the instruments
/// whose pages can still be resolved.
#[derive(Debug, Serialize, ToSchema)]
pub struct InstrumentListDto {
    pub instruments: Vec<InstrumentDto>,
    pub missing: Vec<Uuid>,
}

/// Data for recording an instrument by an administrator or synchronisation.
///
/// The identifier may be omitted: the server then assigns it. The currency
/// fields are required because a missing currency cannot be distinguished from
/// an unknown value in the stored catalogue.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateInstrumentRequest {
    #[serde(default)]
    pub id: Option<Uuid>,
    pub kind: Option<String>,
    pub symbol: String,
    pub title: String,
    pub denomination_currency: String,
    pub settlement_currency: String,
    pub quote_currency: String,
    pub metadata: Option<InstrumentMetadataDto>,
}

/// Transport namespace of an external instrument code. A separate type because
/// the core's `AliasNamespace` knows nothing about OpenAPI and should not.
///
/// The five values are the whole domain: a code belongs to exactly one of these
/// registers, and there is no «other». Enumerating them in the contract is the
/// point — a client that has to guess the register guesses wrong.
///
/// Each register is explained in [`AliasNamespaceDto::VOCABULARY`] rather than
/// in a doc comment per variant: utoipa renders a unit-variant enum as a bare
/// list of strings and discards those comments, so a meaning written there
/// reaches a reader of this file and nobody else. The published schema is a
/// `oneOf` built by `vocabulary::described_vocabulary`, the same shape the
/// verdict, refusal and data-quality codes are published in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AliasNamespaceDto {
    Isin,
    MoexSecid,
    Ticker,
    Figi,
    BrokerCode,
}

impl AliasNamespaceDto {
    /// Every register with the sentence that explains it, in declaration order.
    ///
    /// The code half is taken from the domain, so the contract cannot come to
    /// disagree with what the server accepts; only the meaning is written here.
    const VOCABULARY: &'static [(&'static str, &'static str)] = &[
        (
            AliasNamespace::Isin.code(),
            "ISIN — the international securities identification number, twelve characters beginning with a country code. The register a prospectus, a depositary statement or a broker report prints by default, and the one to reach for when the document offers more than one code.",
        ),
        (
            AliasNamespace::MoexSecid.code(),
            "The Moscow Exchange security identifier, exactly as the exchange publishes it in `SECID`. It names a security on that exchange and nowhere else.",
        ),
        (
            AliasNamespace::Ticker.code(),
            "An exchange ticker. The shortest code and the least reliable one: tickers are reused between venues and reassigned over time, so a ticker identifies a security only next to the venue and the date it was read on.",
        ),
        (
            AliasNamespace::Figi.code(),
            "FIGI — the OpenFIGI instrument identifier, twelve characters. Unlike an ISIN it is never reassigned, which makes it the register to prefer when a security's history matters.",
        ),
        (
            AliasNamespace::BrokerCode.code(),
            "A broker's internal code. Different brokers use different codes for one security, so this register is meaningful only beside the broker whose report the code was read from.",
        ),
    ];

    /// The code as it appears on the wire.
    #[must_use]
    pub const fn code(self) -> &'static str {
        self.to_domain().code()
    }

    #[must_use]
    pub const fn to_domain(self) -> AliasNamespace {
        match self {
            Self::Isin => AliasNamespace::Isin,
            Self::MoexSecid => AliasNamespace::MoexSecid,
            Self::Ticker => AliasNamespace::Ticker,
            Self::Figi => AliasNamespace::Figi,
            Self::BrokerCode => AliasNamespace::BrokerCode,
        }
    }

    #[must_use]
    pub const fn from_domain(namespace: AliasNamespace) -> Self {
        match namespace {
            AliasNamespace::Isin => Self::Isin,
            AliasNamespace::MoexSecid => Self::MoexSecid,
            AliasNamespace::Ticker => Self::Ticker,
            AliasNamespace::Figi => Self::Figi,
            AliasNamespace::BrokerCode => Self::BrokerCode,
        }
    }
}

impl PartialSchema for AliasNamespaceDto {
    fn schema() -> RefOr<Schema> {
        described_vocabulary(
            "The register an external instrument code belongs to. Together with the code itself it is the external code: neither half means anything alone, and there is no «other» register to fall back on — a code that fits none of these five is a code this route cannot resolve.",
            Self::VOCABULARY,
        )
    }
}

impl ToSchema for AliasNamespaceDto {}

/// The question the agent skill calls «resolve an external code as of a date»:
/// which instrument is behind this code, on this document's date.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ResolveInstrumentRequest {
    /// The register the code belongs to. Together with `value` it is the
    /// **external code**: `isin` and `RU000A0JX0J2` name one register and one
    /// code in it, and neither half means anything alone.
    pub namespace: AliasNamespaceDto,
    /// The code itself, exactly as the document prints it — the other half of
    /// the external code.
    pub value: String,
    /// Document date. Required: ISIN changes, and there is no «current»
    /// answer (§4.7).
    ///
    /// **Two refusals follow from that, and they must not be confused.** A code
    /// that is *unknown* means there is no such security in the catalogue at
    /// all: the instrument has to be created, that is the owner's work, and an
    /// agent is forbidden to write to the catalogue — a restriction of rights,
    /// not an absence of the capability. A code that is known, but
    /// *not on this date*, means the code exists and its interval of validity
    /// does not cover the date sent here; check the document's date first,
    /// because the date is by far the likelier error.
    ///
    /// The second case is almost always corrupted data rather than a gap in the
    /// catalogue: a code introduced by a corporate action, printed in a document
    /// dated before that action, means the document or its date was assembled
    /// wrongly.
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub on: Date,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ResolvedInstrumentDto {
    pub instrument: String,
}
/// Manual market synchronisation parameters.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum MarketSourceDto {
    Moex {
        engine: String,
        market: String,
        board: String,
        secid: String,
        instrument: Uuid,
    },
    CbrDaily,
    /// The CBR's accounting prices of gold and the other metals, in rubles per
    /// gram. A series of its own, apart from the daily currency sheet: it is a
    /// different file, published on its own days.
    CbrGold,
    CbrDynamic {
        cbr_currency_id: String,
        to: CurrencyDto,
    },
    CbrKeyRate,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct MarketSyncRequest {
    pub source: MarketSourceDto,
    pub from: String,
    pub to: String,
}

// ---------------------------------------------------------------------
// Journal facts: corporate actions and offers (§4.7, §3.5).
//
// A separate input, rather than new members of `OperationKindDto`. The reason
// is mechanical: a corporate action's record date is part of the
// fact, while the operation date model cannot express it at all
// (`OperationDates` hard-codes `entitlement: None`).
//
// No arbitrary `EventKind` is accepted here: the input accepts exactly the
// families listed below.
// ---------------------------------------------------------------------

/// Amount with currency in the transport layer.
///
/// A nested object rather than a pair of adjacent fields: compensation for a replacement
/// is optional, and a flat pair would require an optional currency —
/// that is, a «currency without an amount» state, which cannot occur.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AmountDto {
    /// Decimal number as a string: binary floating-point loses pennies.
    #[schema(example = "1000.00")]
    pub amount: String,
    pub currency: CurrencyDto,
}

impl AmountDto {
    /// A posted sum on its way out, rendered the way a leg's is: major units as
    /// a decimal string, because binary floating-point loses pennies.
    #[must_use]
    pub fn from_money(money: Money) -> Self {
        Self {
            amount: money.to_calc_dec().inner().to_string(),
            currency: CurrencyDto::from_domain(money.currency()),
        }
    }

    fn to_money(&self, field: &str) -> Result<Money, Rejection> {
        Ok(Money::new(
            PostedMinor::new(minor(&self.amount, self.currency, field)?),
            self.currency.to_domain(),
        ))
    }

    /// Value per security: this is not account money but face value, so it
    /// is not measured in minor units and must not be rounded.
    fn to_per_unit(&self, field: &str) -> Result<PerUnitAmount, Rejection> {
        Ok(PerUnitAmount::new(
            Dec::new(decimal(&self.amount, field)?),
            self.currency.to_domain(),
        ))
    }
}

/// How the fractional part was handled during replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FractionalTreatmentDto {
    CashCompensated,
    RoundedDown,
    NotApplicable,
}

impl FractionalTreatmentDto {
    #[must_use]
    pub const fn to_domain(self) -> FractionalTreatment {
        match self {
            Self::CashCompensated => FractionalTreatment::CashCompensated,
            Self::RoundedDown => FractionalTreatment::RoundedDown,
            Self::NotApplicable => FractionalTreatment::NotApplicable,
        }
    }
}

/// Rule for carrying over tax cost during replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BasisTransferRuleDto {
    CarryOver,
    Restart,
}

impl BasisTransferRuleDto {
    #[must_use]
    pub const fn to_domain(self) -> BasisTransferRule {
        match self {
            Self::CarryOver => BasisTransferRule::CarryOver,
            Self::Restart => BasisTransferRule::Restart,
        }
    }
}

/// Corporate action in the transport layer. Amounts are **positive**:
/// the ingestion layer applies the disposal sign, not the client.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CorporateActionDto {
    /// Amortisation: face value decreases, cash is received, and the number
    /// of securities does not change.
    PartialRedemption {
        instrument: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        custody: Option<Uuid>,
        quantity: String,
        principal_returned_per_unit: AmountDto,
        compensation: AmountDto,
        #[serde(with = "iso_date")]
        #[schema(value_type = String, format = Date, example = "2026-05-20")]
        effective_date: Date,
        #[serde(
            default,
            with = "iso_date::option",
            skip_serializing_if = "Option::is_none"
        )]
        #[schema(value_type = Option<String>, format = Date)]
        record_date: Option<Date>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grounds: Option<String>,
    },
    /// Final redemption: face value is repaid in full and the security
    /// is disposed of.
    Redemption {
        instrument: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        custody: Option<Uuid>,
        quantity: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        principal_returned_per_unit: Option<AmountDto>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        posted_principal: Option<AmountDto>,
        compensation: AmountDto,
        #[serde(with = "iso_date")]
        #[schema(value_type = String, format = Date)]
        effective_date: Date,
        #[serde(
            default,
            with = "iso_date::option",
            skip_serializing_if = "Option::is_none"
        )]
        #[schema(value_type = Option<String>, format = Date)]
        record_date: Option<Date>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grounds: Option<String>,
    },
    /// Replacement: a predecessor security is exchanged for a successor security.
    Conversion {
        predecessor: Uuid,
        successor: Uuid,
        custody: Uuid,
        /// How many successor securities correspond to one
        /// predecessor security.
        ratio: String,
        quantity_in: String,
        quantity_out: String,
        fractional: FractionalTreatmentDto,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compensation: Option<AmountDto>,
        #[serde(with = "iso_date")]
        #[schema(value_type = String, format = Date)]
        effective_date: Date,
        #[serde(
            default,
            with = "iso_date::option",
            skip_serializing_if = "Option::is_none"
        )]
        #[schema(value_type = Option<String>, format = Date)]
        record_date: Option<Date>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grounds: Option<String>,
        basis_transfer: BasisTransferRuleDto,
    },
}

impl CorporateActionDto {
    fn to_domain(&self) -> Result<CorporateAction, Rejection> {
        Ok(match self {
            Self::PartialRedemption {
                instrument,
                custody,
                quantity,
                principal_returned_per_unit,
                compensation,
                effective_date,
                record_date,
                grounds,
            } => CorporateAction::PartialRedemption {
                instrument: InstrumentId(*instrument),
                custody: custody.map(CustodyId),
                quantity: Quantity(Dec::new(decimal(quantity, "quantity")?)),
                principal_returned_per_unit: principal_returned_per_unit
                    .to_per_unit("principal_returned_per_unit")?,
                compensation: compensation.to_money("compensation")?,
                effective_date: *effective_date,
                record_date: *record_date,
                grounds: grounds.clone(),
                basis_allocation: iaam_core::event::allocation::BasisAllocation::default(),
            },
            Self::Redemption {
                instrument,
                custody,
                quantity,
                principal_returned_per_unit,
                posted_principal,
                compensation,
                effective_date,
                record_date,
                grounds,
            } => CorporateAction::Redemption {
                instrument: InstrumentId(*instrument),
                custody: custody.map(CustodyId),
                quantity: Quantity(Dec::new(decimal(quantity, "quantity")?)),
                principal_returned_per_unit: match (principal_returned_per_unit, posted_principal) {
                    (Some(amount), None) => iaam_core::money::ReturnedPrincipal::PerUnit(
                        amount.to_per_unit("principal_returned_per_unit")?,
                    ),
                    (None, Some(amount)) => iaam_core::money::ReturnedPrincipal::Posted(
                        amount.to_money("posted_principal")?,
                    ),
                    _ => {
                        return Err(Rejection {
                            field: "principal_returned_per_unit".into(),
                            expected:
                                "exactly one of principal_returned_per_unit or posted_principal"
                                    .into(),
                            actual: "both or neither principal representations".into(),
                        });
                    }
                },
                compensation: compensation.to_money("compensation")?,
                effective_date: *effective_date,
                record_date: *record_date,
                grounds: grounds.clone(),
            },
            Self::Conversion {
                predecessor,
                successor,
                custody,
                ratio,
                quantity_in,
                quantity_out,
                fractional,
                compensation,
                effective_date,
                record_date,
                grounds,
                basis_transfer,
            } => CorporateAction::Conversion {
                predecessor: InstrumentId(*predecessor),
                successor: InstrumentId(*successor),
                custody: CustodyId(*custody),
                ratio: Dec::new(decimal(ratio, "ratio")?),
                quantity_in: Quantity(Dec::new(decimal(quantity_in, "quantity_in")?)),
                quantity_out: Quantity(Dec::new(decimal(quantity_out, "quantity_out")?)),
                fractional: fractional.to_domain(),
                compensation: match compensation {
                    Some(amount) => Some(amount.to_money("compensation")?),
                    None => None,
                },
                effective_date: *effective_date,
                record_date: *record_date,
                grounds: grounds.clone(),
                basis_transfer: basis_transfer.to_domain(),
            },
        })
    }
}

/// Offer fact in the transport layer.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OfferExerciseDto {
    /// Submitted application: it moves neither cash nor securities.
    Submitted {
        submission: Uuid,
        /// The window identifier is derived from `(instrument, execution_date)`.
        /// An arbitrary UUID will result in an unresolved application; old facts
        /// are not revalidated because the journal is append-only.
        window: Uuid,
        instrument: Uuid,
        quantity: String,
    },
    /// Withdrawal of an application in full or in part.
    Cancelled { submission: Uuid, quantity: String },
    /// Completed buyback: the security is disposed of for cash.
    Settled {
        submission: Uuid,
        instrument: Uuid,
        custody: Uuid,
        quantity: String,
        gross: AmountDto,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fee: Option<AmountDto>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        accrued_interest: Option<AmountDto>,
    },
}

impl OfferExerciseDto {
    fn to_domain(&self) -> Result<OfferExerciseAction, Rejection> {
        Ok(match self {
            Self::Submitted {
                submission,
                window,
                instrument,
                quantity,
            } => OfferExerciseAction::Submitted {
                submission: OfferSubmissionId(*submission),
                window: OfferWindowId(*window),
                instrument: InstrumentId(*instrument),
                quantity: Quantity(Dec::new(decimal(quantity, "quantity")?)),
            },
            Self::Cancelled {
                submission,
                quantity,
            } => OfferExerciseAction::Cancelled {
                submission: OfferSubmissionId(*submission),
                quantity: Quantity(Dec::new(decimal(quantity, "quantity")?)),
            },
            Self::Settled {
                submission,
                instrument,
                custody,
                quantity,
                gross,
                fee,
                accrued_interest,
            } => OfferExerciseAction::Settled {
                submission: OfferSubmissionId(*submission),
                instrument: InstrumentId(*instrument),
                custody: CustodyId(*custody),
                quantity: Quantity(Dec::new(decimal(quantity, "quantity")?)),
                gross: gross.to_money("gross")?,
                fee: match fee {
                    Some(amount) => Some(amount.to_money("fee")?),
                    None => None,
                },
                accrued_interest: match accrued_interest {
                    Some(amount) => Some(amount.to_money("accrued_interest")?),
                    None => None,
                },
            },
        })
    }
}

/// Journal fact: a corporate action or an offer.
///
/// Two families under one roof — a shared ingestion channel, not a shared
/// nature: a corporate action is decided by the issuer, while an offer is submitted by
/// the owner (`iaam-core/src/event/offer.rs`).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum JournalFactDto {
    /// Dates within the fact itself: the effective date is part of its
    /// identity, not a property of submission.
    CorporateAction { action: CorporateActionDto },
    /// An offer has no date of its own, so the client supplies the day:
    /// the ingestion layer has no basis for inventing it.
    OfferExercise {
        action: OfferExerciseDto,
        #[serde(with = "iso_date")]
        #[schema(value_type = String, format = Date, example = "2026-04-20")]
        day: Date,
    },
}

/// One journal fact in a batch.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct JournalEventDto {
    pub account: Uuid,
    /// Flat, as with an operation: the client of a single API should not have to remember,
    /// that one input has the fact kind at the root, while the neighbouring one has it —
    /// inside a nested object.
    #[serde(flatten)]
    pub fact: JournalFactDto,
    /// As on [`OperationDto::idempotency_key`], including the failure it makes
    /// easy: a corrected fact re-sent under a key already recorded is answered
    /// `duplicate` and changes nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_operation_id: Option<String>,
}

impl JournalEventDto {
    /// The only place where the journal fact transport meets
    /// the domain. A rejection is returned with the field, expected value, and received value —
    /// this is the `422` response body (§13).
    pub fn to_domain(&self) -> Result<SubmittedJournalEvent, Rejection> {
        let fact = match &self.fact {
            JournalFactDto::CorporateAction { action } => {
                JournalFact::CorporateAction(action.to_domain()?)
            }
            JournalFactDto::OfferExercise { action, day } => JournalFact::OfferExercise {
                action: action.to_domain()?,
                day: *day,
            },
        };
        Ok(SubmittedJournalEvent {
            account: AccountId(self.account),
            fact,
            cash_posted: None,
            idempotency_key: self.idempotency_key.clone(),
            source_operation_id: self.source_operation_id.clone(),
        })
    }
}

/// Request to ingest journal facts.
///
/// The free-text `source_label` this request used to carry is gone, and it is
/// the same removal [`SubmitOperationsRequest`] made: it reached no production
/// path, so a caller writing `manual entry` into it was naming nothing, and a
/// field accepted and ignored is worse than one that is absent — it reads like
/// the answer to «where did these come from» and is not. What answers that
/// question is `source`, and it is the same declaration every other channel
/// takes. Unknown members are ignored, so a caller still sending the old field
/// is answered exactly as it was.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SubmitJournalEventsRequest {
    /// The source these facts arrive under, and the import within it.
    ///
    /// **One declaration for the batch, not one per fact**, and that follows
    /// from what a source is: it is keyed on one account, and every fact here
    /// already names an account of its own. A declaration is therefore a
    /// statement about all of them, and a fact naming another account is
    /// refused before anything is written — the whole batch, not the row. An
    /// unreadable fact is one fact the caller got wrong and its neighbours
    /// stand; a fact for another account contradicts the declaration the caller
    /// made over all of them, and writing the agreeing half would record a
    /// half-import under an identity that names the wrong account. A batch that
    /// genuinely spans two accounts is two calls, exactly as it is on
    /// `POST /v1/ingest/operations`.
    ///
    /// Omitting it is still allowed and still means what it always meant: the
    /// facts arrive under a source minted for this request, which nothing can
    /// name again. Such facts cannot be retracted as a group, and a
    /// resubmission that identifies them only by what its source printed is
    /// recorded a second time — §10.6 scopes that identifier to the source, and
    /// the second call is a second source. That is the behaviour every caller
    /// written before this field had, kept so that none of them breaks; it is
    /// not a default worth choosing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<DeclaredSourceDto>,
    pub events: Vec<JournalEventDto>,
}

/// One page of the owner's journal.
///
/// Its own rows sit in `rows`, one recorded event per entry. The page carries
/// `next` beside them rather than a total count: counting the whole journal to
/// answer "how many more" is work nobody asked for, and the position to resume
/// from could not be read off a row either way — an absent `next` means this
/// was the last page, which no row states.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct JournalPageDto {
    /// The events on this page, in the order the underlying read produced
    /// them.
    pub rows: Vec<JournalEventReadDto>,
    /// Pass back as `after` to read the next page. For a filtered read, this
    /// advances over rows the filter dropped, so the page may contain fewer
    /// rows than `limit` or be empty while `next` is still present. Absent
    /// means this was the last page and is the only thing that ends a walk; it
    /// is not an empty string, which would read as "start again".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// Movement aggregates over the owner's journal.
///
/// `groups` carries every aggregate this call folded rows into, one per
/// distinct combination of the dimensions the caller grouped by. There is
/// nothing yet published about the answer as a whole that a group could not
/// state on its own, which is why this object holds nothing beside it.
///
/// This is not a balance: the groups fold movement in the selected window and
/// do not read opening assertions. The balances report is the answer that
/// combines movement with an opening assertion.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct JournalAggregateDto {
    /// One aggregate per distinct combination of the dimensions grouped by.
    pub groups: Vec<JournalAggregateGroupDto>,
}

/// One journal movement aggregate.
///
/// `account` and `currency` are the leg grouping keys. They are not copied from
/// the event's filing account, because one event can post cash to another
/// account and one event can carry more than one currency.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct JournalAggregateGroupDto {
    pub account: Option<Uuid>,
    pub currency: Option<CurrencyDto>,
    pub kind: Option<String>,
    /// Calendar month in `YYYY-MM` form when `group_by=month`.
    pub month: Option<String>,
    /// The source identity of the events in this group when
    /// `group_by=source`; absent otherwise. It is the same value rows publish
    /// as `source`, never copied from an account.
    pub source: Option<Uuid>,
    /// The reader that produced the events in this group when
    /// `group_by=reader`; absent otherwise. It is the recorded parser version
    /// the same rows publish as `reader`.
    pub reader: Option<String>,
    pub events: u64,
    /// Cash-bearing legs, one sum per currency. Currencies are never converted.
    pub cash: Vec<AmountDto>,
    #[serde(with = "iso_date::option")]
    #[schema(value_type = Option<String>, format = Date)]
    pub first_effective_date: Option<Date>,
    #[serde(with = "iso_date::option")]
    #[schema(value_type = Option<String>, format = Date)]
    pub last_effective_date: Option<Date>,
}

impl JournalAggregateDto {
    #[must_use]
    pub fn from_domain(value: &iaam_app::scenarios::journal::JournalAggregate) -> Self {
        Self {
            groups: value
                .groups
                .iter()
                .map(|group| JournalAggregateGroupDto {
                    account: group.account.map(|account| account.inner()),
                    currency: group.currency.map(CurrencyDto::from_domain),
                    kind: group.kind.clone(),
                    month: group.month.clone(),
                    source: group.source.map(|source| source.inner()),
                    reader: group.reader.clone(),
                    events: group.events,
                    cash: group
                        .cash
                        .iter()
                        .copied()
                        .map(AmountDto::from_money)
                        .collect(),
                    first_effective_date: group.first_effective_date,
                    last_effective_date: group.last_effective_date,
                })
                .collect(),
        }
    }
}

/// Why a journal event no longer belongs to the effective set.
///
/// Reversal and replacement remain separate states: a reversal has no
/// replacement to fetch, while a replacement names the event that took the
/// target's place.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JournalSupersededByDto {
    Reversal,
    Replacement { event: Uuid },
}

/// A recorded journal event.
///
/// This is the fact as the journal holds it, not the operation that was
/// submitted: ingest normalises an operation into an event and keeps only the
/// event. A caller comparing this against what it posted is comparing two
/// different shapes of the same fact.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct JournalEventReadDto {
    /// The event's identity, the same value ingest returned as `event_id`.
    pub event: Uuid,
    pub account: Uuid,
    /// The date the journal orders this event by.
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub effective_date: Date,
    /// Order within `effective_date`. The pair names the row uniquely and is
    /// what `next` encodes.
    pub sequence: u32,
    /// Time of day as the source stated it, when it stated one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_time: Option<String>,
    /// Event family: `cash_in`, `cash_out`, `trade`, `income` and so on.
    pub kind: String,
    /// The semantic dates the fact carries. Distinct from `effective_date`,
    /// which is the ordering date.
    pub dates: JournalEventDatesDto,
    /// The movement, leg by leg, exactly as recorded. Nothing here is summed:
    /// a total would be a computed number, and this route computes none.
    pub legs: Vec<JournalLegDto>,
    /// The sum the fact states about itself, where it posts no leg that states
    /// one.
    ///
    /// A fact with legs says its money in them, and `legs` above is where you
    /// read it. A fact with none says it only in what it is, and one family does
    /// exactly that: a movement between two accounts of yours whose direction
    /// the source never stated posts nothing at all — nothing can be debited or
    /// credited on a direction nobody gave — and yet the fact records the
    /// magnitude the source printed. Without this field two such facts at
    /// different sums read identically, and correcting one into the other would
    /// change nothing you could see.
    ///
    /// **Not a total, and never a leg repeated.** Absent wherever a leg already
    /// carries the money, so that no number has two places here to be read from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<AmountDto>,
    /// A trade's basis-only fee, which is not repeated as a leg or a total.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub basis_fee: Option<AmountDto>,
    /// What this event did to another event: standalone, reversal, or
    /// replacement. A reversal carries the target's same signed money and is
    /// a correction marker, not a second movement for a total.
    ///
    /// **Use `stands` when folding totals.** Counting a reversal marker along
    /// with the target double-counts the money even though its `kind` is
    /// ordinary.
    pub relation: JournalRelationDto,
    /// Whether this row belongs to the effective set, the set every report
    /// folds. A caller that folds rows without this fact can count correction
    /// money twice.
    ///
    /// `false` has two different meanings, and they are not the same fact:
    /// the row was withdrawn (`superseded_by` says which way), or the row is a
    /// correction marker (`relation` is a reversal) whose money is its target's
    /// money and would be counted twice.
    ///
    /// `superseded_by` alone is not the test: it names the withdrawn row and
    /// never the reversal that withdrew it.
    pub stands: bool,
    /// Whether this event was withdrawn without a replacement, or was replaced
    /// by the named event. This is published on the withdrawn row itself, so
    /// an account or touching filter does not hide the correction that explains
    /// it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<JournalSupersededByDto>,
    pub confidence: JournalConfidenceDto,
    /// The client key supplied at ingest, if one was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    /// The exact key consumed by a `row` category matcher.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_key: Option<String>,
    /// Identity of the source this row arrived from. Derived from the owner,
    /// the account and the channel when the caller declared a source, and
    /// minted per request when it did not.
    pub source: Uuid,
    /// The reader that produced this row: the parser version recorded on its
    /// provenance, exactly the value `?reader=` matches. A broker's reading,
    /// a manual or legacy entry, and a particular reading of the same account
    /// are told apart by this field rather than by the source alone.
    pub reader: String,
    /// The import this row arrived in, when the submission that carried it
    /// named one.
    ///
    /// The identifier a retraction is decided on, and the reason it is
    /// published beside `source` rather than left to be derived: `source`
    /// answers «which channel of which account», which covers every import that
    /// ever arrived that way, and `POST /v1/corrections/imports` takes the
    /// whole of that when the caller names no label. A client reading a row
    /// back could see the channel and still not know whether taking this row
    /// back would take one statement or a year of them.
    ///
    /// It is not an address the way `import_session` is — nothing accepts it as
    /// a path segment, because an import is derived from a declaration rather
    /// than minted, and the way to name it again is to repeat the account,
    /// channel and label it was declared with. What it is good for is
    /// comparison: two rows carrying the same value are one import, and that is
    /// the group a retraction takes.
    ///
    /// Absent for every row whose submission declared no label — including
    /// every row of a channel that declares no source at all — and for
    /// everything recorded before imports could be named. The two are not
    /// distinguishable, so absence is «no import is recorded», never «this row
    /// belongs to no import».
    #[serde(skip_serializing_if = "Option::is_none")]
    pub import: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_operation_id: Option<String>,
    /// The category the source itself put on the row: what the money was
    /// **for**, in the source's own word. Evidence about what the source said,
    /// never the owner's own decision.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_category: Option<String>,
    /// The source's own word for what the operation **was** — its
    /// operation-type cell. Evidence, exactly as the category beside it is, and
    /// a different fact: a classification rule matches this one and a category
    /// rule matches that one.
    ///
    /// Absent for every fact recorded before schema version 14, including the
    /// rows submitted as observations whose operation word went into
    /// `source_category`. Nothing rewrites those — the journal is append-only,
    /// and what they carry is what the observation path meant at the time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_kind: Option<String>,
    /// The description or counterparty the source printed on the row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The import session this fact was committed out of.
    ///
    /// The act that put the row here, not merely the place it came from.
    /// `source` says which channel of which account produced it and covers
    /// every import that ever arrived that way; this names the one submission,
    /// and it is an address: `GET /v1/import-sessions/{session}` returns the
    /// rows that were held, the questions that were answered and the control
    /// figures the source printed, and `?import_session=` on this same route
    /// returns exactly the facts that commit wrote.
    ///
    /// Absent for every fact that reached the journal without a session —
    /// `POST /v1/ingest/operations`, a broker synchronisation, a correction —
    /// and for every fact recorded before the field existed. The two are not
    /// distinguishable, so absence is «no session is recorded», never «no
    /// session exists».
    #[serde(skip_serializing_if = "Option::is_none")]
    pub import_session: Option<Uuid>,
    /// Which of your standing classification rules filed this row.
    ///
    /// The one thing about a recorded fact that nothing else here answers.
    /// Every other field says what the source printed or which submission
    /// brought the row in; this says why it was filed the way it was, and it is
    /// what `?settled_by_rule=` on this route selects by.
    ///
    /// **Absent means nothing was recorded about it, and never «no rule filed
    /// this».** A row settled without a rule carries the object with
    /// `settled_by` reading `no_rule`, which is a statement; absence covers
    /// every fact recorded before this field existed and every route that writes
    /// without reading the row against your rules — a correction, a broker
    /// synchronisation. Reading absence as «you decided this one yourself» says
    /// something the journal never did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_settlement: Option<JournalRuleSettlementDto>,
}

/// What a fact records about the rule that filed it.
///
/// One object rather than fields spread across the row, because it is one
/// statement: the word, the sentence for it, and the rule it names are true
/// together or not at all.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct JournalRuleSettlementDto {
    /// `rule` where one of your standing rules filed the row,
    /// `answered_minting_rule` where you answered the row yourself and that
    /// same answer became the rule, and `no_rule` where the row was read
    /// against your rules and none matched — your account directory recognised
    /// the other side, the source asserted it, you answered and the answer
    /// generalised into nothing, or the operation arrived already decided.
    ///
    /// The first two both name a rule in `rule` below, and they are the rows
    /// `settled_by_rule` returns together: they are one decision of yours, and
    /// the group it reached is the rows your answer settled plus the rows the
    /// rule went on to file. They stay two words because they are two different
    /// claims about **who decided** — under `rule` you were never asked.
    ///
    /// The whole object being absent is a fourth state and is none of these: it
    /// means nothing was recorded about rules for that fact, which is never
    /// evidence that no rule was involved.
    pub settled_by: String,
    /// The same determination in words.
    pub explanation: String,
    /// The rule that filed the row, where one did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule: Option<Uuid>,
    /// The version of that rule at the time it filed the row.
    ///
    /// A version counts your decisions, not a rule's own revisions: every rule
    /// you write takes the next number in your sequence, and editing one
    /// retires it and writes a new rule under a new identifier and the next
    /// number. Recorded beside the identifier because the pair is what names
    /// the decision — a rule you retire later still names the decision that
    /// filed this row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
}

impl JournalRuleSettlementDto {
    #[must_use]
    pub fn from_domain(settlement: &iaam_core::event::provenance::RuleSettlement) -> Self {
        Self {
            settled_by: settlement.code().to_owned(),
            explanation: settlement_explanation(settlement).to_owned(),
            rule: settlement.rule().map(|(rule, _)| rule.inner()),
            version: settlement.rule().map(|(_, version)| version),
        }
    }
}

/// One static sentence per word, published from one function, so two readers of
/// the same value cannot be told two different things about it.
const fn settlement_explanation(
    settlement: &iaam_core::event::provenance::RuleSettlement,
) -> &'static str {
    match settlement {
        iaam_core::event::provenance::RuleSettlement::NoRule => {
            "no standing rule of yours filed this row; it was settled some other way"
        }
        iaam_core::event::provenance::RuleSettlement::Rule { .. } => {
            "a standing rule of yours matched the row and filed it"
        }
        iaam_core::event::provenance::RuleSettlement::AnsweredMintingRule { .. } => {
            "you answered this row yourself, and that same answer became the standing rule named \
             here"
        }
    }
}

/// The semantic dates a journal event carries. Absent means unknown, which is
/// not the same as a date equal to the ordering date.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
pub struct JournalEventDatesDto {
    #[serde(with = "iso_date::option", skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = Date)]
    pub trade: Option<Date>,
    #[serde(with = "iso_date::option", skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = Date)]
    pub settled: Option<Date>,
    #[serde(with = "iso_date::option", skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = Date)]
    pub cash_posted: Option<Date>,
    #[serde(with = "iso_date::option", skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = Date)]
    pub entitlement: Option<Date>,
    #[serde(with = "iso_date::option", skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = Date)]
    pub paid: Option<Date>,
    /// The tax year the event belongs to, when the fact states one of its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tax_period: Option<i32>,
}

impl JournalEventDatesDto {
    fn from_domain(dates: iaam_core::dates::EventDates) -> Self {
        Self {
            trade: dates.trade.map(|date| date.inner()),
            settled: dates.settled.map(|date| date.inner()),
            cash_posted: dates.cash_posted.map(|date| date.inner()),
            entitlement: dates.entitlement.map(|date| date.inner()),
            paid: dates.paid.map(|date| date.inner()),
            tax_period: dates.tax_period_override.map(|period| period.0),
        }
    }
}

/// One movement leg of a journal event.
///
/// The sign is the direction: positive is into the named account or custody
/// place, negative is out of it.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct JournalLegDto {
    pub kind: JournalLegKindDto,
    pub account: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custody: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instrument: Option<Uuid>,
    /// The posted amount in major units, as recorded. Present on every leg
    /// that moves money.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<CurrencyDto>,
    /// The quantity moved, on a securities leg.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity: Option<String>,
}

impl JournalLegDto {
    fn from_domain(leg: &iaam_core::event::leg::Leg) -> Self {
        Self {
            kind: JournalLegKindDto::from_domain(leg.kind),
            account: leg.account.inner(),
            custody: leg.custody.map(|custody| custody.inner()),
            instrument: leg.instrument.map(|instrument| instrument.inner()),
            amount: leg
                .money
                .map(|money| money.to_calc_dec().inner().to_string()),
            currency: leg
                .money
                .map(|money| CurrencyDto::from_domain(money.currency())),
            quantity: leg.quantity.map(|quantity| quantity.0.inner().to_string()),
        }
    }
}

/// What a leg moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum JournalLegKindDto {
    /// Cash in an account.
    Cash,
    /// Quantity of a security.
    SecurityQuantity,
    /// Outstanding principal being amortised.
    Principal,
    Fee,
    Tax,
}

impl JournalLegKindDto {
    const fn from_domain(kind: iaam_core::event::leg::LegKind) -> Self {
        match kind {
            iaam_core::event::leg::LegKind::Cash => Self::Cash,
            iaam_core::event::leg::LegKind::SecurityQuantity => Self::SecurityQuantity,
            iaam_core::event::leg::LegKind::Principal => Self::Principal,
            iaam_core::event::leg::LegKind::Fee => Self::Fee,
            iaam_core::event::leg::LegKind::Tax => Self::Tax,
        }
    }
}

/// Whether this event stands alone or corrects another.
///
/// A reader that cannot see this reads a retracted fact as a live one, which
/// is the one misreading of a journal that changes every number derived from it.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
pub struct JournalRelationDto {
    pub kind: JournalRelationKindDto,
    /// The event corrected. Present exactly when `kind` is not `none`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<Uuid>,
}

impl JournalSupersededByDto {
    const fn from_domain(value: SupersededBy) -> Self {
        match value {
            SupersededBy::Reversal => Self::Reversal,
            SupersededBy::Replacement(event) => Self::Replacement {
                event: event.inner(),
            },
        }
    }
}

impl JournalRelationDto {
    const fn from_domain(relation: iaam_core::event::Relation) -> Self {
        match relation {
            iaam_core::event::Relation::None => Self {
                kind: JournalRelationKindDto::None,
                target: None,
            },
            iaam_core::event::Relation::Reversal { target } => Self {
                kind: JournalRelationKindDto::Reversal,
                target: Some(target.inner()),
            },
            iaam_core::event::Relation::Replacement { target } => Self {
                kind: JournalRelationKindDto::Replacement,
                target: Some(target.inner()),
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum JournalRelationKindDto {
    /// A standalone fact.
    None,
    /// Reverses the event named by `target`.
    Reversal,
    /// Replaces the event named by `target`. Always follows a reversal.
    Replacement,
}

/// How far the recorded fact is confirmed by its source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum JournalConfidenceDto {
    /// The source confirms the fact.
    Known,
    /// The value was reconstructed or estimated.
    Estimated,
    /// The value is unknown, and is not to be read as zero.
    Unknown,
}

impl JournalConfidenceDto {
    const fn from_domain(confidence: iaam_core::event::Confidence) -> Self {
        match confidence {
            iaam_core::event::Confidence::Known => Self::Known,
            iaam_core::event::Confidence::Estimated => Self::Estimated,
            iaam_core::event::Confidence::Unknown => Self::Unknown,
        }
    }
}

impl JournalEventReadDto {
    #[must_use]
    pub fn from_domain(view: &iaam_app::scenarios::journal::JournalEventView) -> Self {
        Self {
            event: view.event.inner(),
            account: view.account.inner(),
            effective_date: view.effective_date,
            sequence: view.sequence,
            source_time: view.source_time.map(format_source_time),
            kind: view.kind.to_owned(),
            dates: JournalEventDatesDto::from_domain(view.dates),
            legs: view.legs.iter().map(JournalLegDto::from_domain).collect(),
            amount: view.amount.map(AmountDto::from_money),
            basis_fee: view.basis_fee.map(AmountDto::from_money),
            relation: JournalRelationDto::from_domain(view.relation),
            superseded_by: view.superseded_by.map(JournalSupersededByDto::from_domain),
            stands: view.stands,
            confidence: JournalConfidenceDto::from_domain(view.confidence),
            idempotency_key: view.idempotency_key.clone(),
            row_key: view.row_key.clone(),
            source: view.source.inner(),
            reader: view.reader.clone(),
            import: view.import.map(|import| import.inner()),
            source_operation_id: view.source_operation_id.clone(),
            source_category: view.source_category.clone(),
            source_kind: view.source_kind.clone(),
            description: view.description.clone(),
            import_session: view.import_session.map(|session| session.inner()),
            rule_settlement: view
                .rule_settlement
                .as_ref()
                .map(JournalRuleSettlementDto::from_domain),
        }
    }
}

/// `HH:MM:SS`, the precision a source states a time of day to. The journal
/// stores nanoseconds because its ordering needs them; a caller reading a row
/// back does not.
fn format_source_time(time: time::Time) -> String {
    let (hour, minute, second) = time.as_hms();
    format!("{hour:02}:{minute:02}:{second:02}")
}

// ---------------------------------------------------------------------------
// An operation's history (iaam-rzh0)
// ---------------------------------------------------------------------------

/// One operation's life: what it was when it arrived, and every act since.
///
/// This is a correction history, not a transfer pairing view. If the requested
/// event is a leg that was paired with another event, the counterpart is not included
/// here, and its absence does not mean there is no counterpart. Joining paired legs
/// requires a separate contract and is not performed by this route.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct OperationHistoryDto {
    /// The acts, **oldest first**, because a history is read forwards: he wants
    /// to see what the operation was before he sees what it became.
    ///
    /// The whole of it, always. There is no pagination here and no page size to
    /// pass, on purpose: the length of this list is the number of times the
    /// owner changed his mind about one row, and a page boundary falling in the
    /// middle of a history would hide the very thing the history exists to show.
    pub steps: Vec<OperationHistoryStepDto>,
    /// The fact that counts now.
    ///
    /// Absent where the operation ends in a retraction, because nothing stands
    /// after one. It is the identifier of the last step's `state`, published
    /// beside the steps so that a caller about to act on the operation —
    /// correcting it once more — need not work out which step that is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<Uuid>,
}

/// One act the owner took, with the state it left behind.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct OperationHistoryStepDto {
    /// Which of the three things happened.
    pub act: HistoryActDto,
    /// When the act was **recorded by this instance**, RFC 3339.
    ///
    /// Not when the operation happened, and never an effective date. A
    /// correction written in March to a fact effective in January is a March act
    /// about a January fact, and a reader that confused the two would date the
    /// owner's change of mind to the day of the operation he changed his mind
    /// about. The effective date is on `state`, where it belongs.
    ///
    /// One act can be two facts, each carrying its own stamp; the earlier of the
    /// two is published, because that is when the act reached the journal and a
    /// caller is free to send the two halves in either order.
    pub at: String,
    /// The fact as it stands after this act.
    ///
    /// Absent after a retraction, because nothing stands after one. It is the
    /// same view `GET /v1/journal/events` returns, so the two routes can never
    /// describe one fact differently.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<JournalEventReadDto>,
    /// Which aspects of the fact this act made different from the previous
    /// state.
    ///
    /// Empty on an arrival, which changed nothing because there was nothing
    /// before it, and after a retraction, which left no state to compare. The
    /// one arrival where empty does not mean that is a history beginning at a
    /// fact whose target this journal does not hold — see `arrived` in the
    /// vocabulary below.
    ///
    /// It **names** where the difference is and is deliberately not a rendered
    /// before-and-after: the state before and the state after are both published
    /// beside it, so rendering the difference as well would be a second answer
    /// to the same question, and the two would come to disagree in front of the
    /// reader.
    ///
    /// «Both states» is as much of each fact as this route publishes, which is
    /// not the whole of it: the raw-row hash and the row locator are left out,
    /// because they answer «which line of which document produced this» and
    /// nothing here names them; the parser version is published on each state
    /// as `reader`. One aspect is named without
    /// being published on its own, and it is stated rather than hidden — see
    /// `kind` on the vocabulary below.
    pub changed: Vec<HistoryChangedAspectDto>,
    /// The reversal this act wrote, where it wrote one.
    ///
    /// Published so that every entry of the history is addressable by name: a
    /// correction of a correction can then be asked about on its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reversal: Option<Uuid>,
    /// The replacement this act wrote, where it wrote one.
    ///
    /// Absent on an arrival and on a retraction, and that absence is the whole
    /// difference between a retraction and a correction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replacement: Option<Uuid>,
}

/// One thing the owner did to an operation, as opposed to one fact the journal
/// holds.
///
/// A correction is normally two facts — a reversal of the target and a
/// replacement of it — and publishing them raw would show two entries for one
/// thing he did and leave the reader to work out that they are one act. The
/// folding is done once, here, and there are three words for it and no more.
/// Where only one half of a correction was written, the act still gets one
/// entry and says which half it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum HistoryActDto {
    /// The fact entered the journal. The first step of every history, and the
    /// only step of most of them.
    ///
    /// It is also the word for a history that begins at a fact naming a target
    /// this journal does not hold. The walk backwards stops at such a target
    /// rather than failing over it, because from here a target that was never
    /// written, one belonging to another owner and one lost to a corrupt
    /// database cannot be told apart: a step saying «there was more before
    /// this» would claim what nothing supports, and one saying «there was not»
    /// would be false.
    ///
    /// `changed` is empty on this step as on any arrival, and here that
    /// emptiness is not the statement it is elsewhere — something did precede
    /// the fact, and this route cannot see it. What speaks about it is
    /// `relation` on `state`, published exactly as the fact carries it, and on
    /// such a step it is the only thing that does.
    Arrived,
    /// A replacement of the target, and the reversal beside it where one was
    /// written: another fact took the target's place. `state` is the
    /// replacement.
    ///
    /// The replacement is what makes the act; the reversal is not required
    /// beside it. A correction is normally the pair and `POST /v1/corrections`
    /// takes both halves in one call, but a replacement submitted on its own is
    /// accepted — the two halves may be sent in separate calls, and a replaced
    /// fact stops counting because it was replaced, not because a reversal
    /// names it. Such an act is published under this word with `reversal`
    /// absent, which is what happened: something took the fact's place.
    Corrected,
    /// A reversal with no replacement: the fact stopped counting and nothing
    /// took its place, so there is no `state` after it.
    ///
    /// A whole import taken back writes exactly the reversal one corrected row
    /// does, and this is the same word for both: what you are looking at is one
    /// operation, and «this was taken back» is the same fact about it either
    /// way. Which act it belonged to is read off the state before the
    /// retraction, which names the import the fact arrived in.
    Retracted,
}

/// Which aspect of the fact an act made different.
///
/// A closed vocabulary, computed from the two facts and not from the two
/// published states beside it. A `state` carries the kind as a word and the
/// legs; the scalars that tell two facts of one family apart are published
/// nowhere on their own, and comparing only what is published would report an
/// empty `changed` on a correction that changed one of them — see `kind` below.
///
/// **A category is not among them, and that is a real limit rather than an
/// omission.** A category is not recorded on the fact at all — it is decided by
/// the owner's category rules when a report is computed — so «I filed this under
/// the wrong category» is not a correction of an operation, and this history
/// will not show it. An empty `changed` that quietly meant «we do not record
/// that» would report that nothing had happened.
///
/// Provenance is not among them either, for the opposite reason: a replacement
/// is a new fact and necessarily carries its own source and its own idempotency
/// key, so calling those changed would mark every correction as having changed
/// them and would say nothing at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum HistoryChangedAspectDto {
    /// The event family — `cash_in`, `trade`, `income` and so on — and the
    /// scalars that tell two facts of one family apart: the side of a trade, the
    /// sort of an income, what a fee was for, whether a tax was withheld or
    /// paid.
    ///
    /// Those scalars are the one thing this vocabulary names that the two states
    /// do not publish on their own: you are told the sort of the fact changed
    /// and read the two states to see how. Naming it is still the better
    /// failure, because the alternative is an empty `changed` on a correction
    /// that really did change something.
    Kind,
    /// What moved: the money and the quantity the legs carry, the instrument
    /// they name, and the figures the fact itself states — which, for a fact
    /// that posts no leg, are the whole of what it says. `amount` on the state
    /// is where you read that one.
    Amount,
    /// Where it moved: the account the fact is filed under, and the account and
    /// custody each leg posts to.
    Account,
    /// When it happened: the date the journal orders the fact by, the time of
    /// day the source stated, and the semantic dates the fact carries.
    Dates,
    /// The source description field, which may carry a description or the
    /// counterparty text printed on the row.
    SourceDescription,
    /// How sure the fact is — and, on a reconstructed opening or a valuation,
    /// what the fact itself asserts about how sure it is.
    Confidence,
}

impl OperationHistoryDto {
    #[must_use]
    pub fn from_domain(history: &iaam_app::scenarios::journal::OperationHistory) -> Self {
        Self {
            steps: history
                .steps
                .iter()
                .map(OperationHistoryStepDto::from_domain)
                .collect(),
            current: history.current.map(|event| event.inner()),
        }
    }
}

impl OperationHistoryStepDto {
    #[must_use]
    pub fn from_domain(step: &iaam_app::scenarios::journal::HistoryStep) -> Self {
        Self {
            act: HistoryActDto::from_domain(step.act),
            at: step.at.clone(),
            state: step.state.as_ref().map(JournalEventReadDto::from_domain),
            changed: step
                .changed
                .iter()
                .copied()
                .map(HistoryChangedAspectDto::from_domain)
                .collect(),
            reversal: step.reversal.map(|event| event.inner()),
            replacement: step.replacement.map(|event| event.inner()),
        }
    }
}

impl HistoryActDto {
    const fn from_domain(act: iaam_app::scenarios::journal::HistoryAct) -> Self {
        match act {
            iaam_app::scenarios::journal::HistoryAct::Arrived => Self::Arrived,
            iaam_app::scenarios::journal::HistoryAct::Corrected => Self::Corrected,
            iaam_app::scenarios::journal::HistoryAct::Retracted => Self::Retracted,
        }
    }
}

impl HistoryChangedAspectDto {
    const fn from_domain(aspect: iaam_app::scenarios::journal::ChangedAspect) -> Self {
        use iaam_app::scenarios::journal::ChangedAspect;
        match aspect {
            ChangedAspect::Kind => Self::Kind,
            ChangedAspect::Amount => Self::Amount,
            ChangedAspect::Account => Self::Account,
            ChangedAspect::Dates => Self::Dates,
            ChangedAspect::SourceDescription => Self::SourceDescription,
            ChangedAspect::Confidence => Self::Confidence,
        }
    }
}

// ---------------------------------------------------------------------------
// Import sessions (iaam-3kru, iaam-6qsa)
// ---------------------------------------------------------------------------

/// Open an import session.
///
/// The declaration is optional and means what it means everywhere else: it names
/// the account, channel and label these rows belong to. Naming it is what lets a
/// second submission of the same import reach the same session rather than
/// opening a parallel one holding half the answers.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OpenImportSessionRequest {
    /// Declaring it and omitting it open **two different products**, and the
    /// choice cannot be revised afterwards: a session's identity is fixed when
    /// it opens.
    ///
    /// **Declared** — a named import. The account is resolved once, here, by
    /// whatever identifier the caller has (see [`DeclaredSourceDto::account`]),
    /// and the response echoes it back. Everything the session later commits is
    /// stamped with a source derived from that account and channel, and with an
    /// import identity when a `label` was given. What this buys is retraction as
    /// a unit: `POST /v1/corrections/imports`, given the same three fields,
    /// retracts exactly this import and leaves the account's other imports in
    /// force. A declaration also reaches the session it already opened rather
    /// than opening a second one holding half the answers, and that recognition
    /// is on the **whole** declaration: a declaration without a label used to be
    /// recognised by nothing and opened a fresh session on every call, which
    /// split one declaration's questions across as many sessions as calls
    /// (iaam-zv54).
    ///
    /// **Absent** — a free session. Nothing scopes it to an account, and rows
    /// for several accounts sit in it together. This is the shape for an export
    /// that covers a whole institution: one session, questions answered once,
    /// one commit. Reading the account requirement on `DeclaredSourceDto` as a
    /// property of sessions is what turns such an export into four staged
    /// imports, and it is not one. Two calls with no declaration open two
    /// sessions, necessarily: there is nothing to recognise a free session by.
    ///
    /// A free session's rows are **also** retractable, since iaam-zv54. They
    /// used to be committed under a source minted for the occasion, which was
    /// neither declared nor reported back, so nothing could name them again;
    /// they now carry a source and an import derived from what the caller
    /// already holds — the account each row names, the channel `session`, and
    /// the session's own identifier as the label. So
    /// `POST /v1/corrections/imports` with
    /// `{"account": <the account>, "channel": "session", "label": <session id>}`
    /// retracts exactly what this session committed for that account. The
    /// session's own `source` field still stays absent, and truthfully: the
    /// session declared none, and the identity is a property of the rows.
    ///
    /// A declared session takes rows for the account it declared and no other.
    /// Feeding it a row that names a different one refuses the whole call
    /// before anything is held: a row for another account would otherwise be
    /// committed under **this** import's identity — recorded against one
    /// account while carrying the import identity of another, so that
    /// retracting either import takes the wrong rows. A free session has no
    /// such check and needs none: nothing scopes it to an account, which is
    /// the point of opening one.
    ///
    /// Sessions opened before the account was recorded are the exception, and
    /// they keep the old behaviour rather than acquiring the check: such a
    /// session stored only the source and import, both one-way derivations, so
    /// there is no account to compare a row with and inventing one from
    /// whoever feeds it next would be inventing the declaration it never
    /// made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<DeclaredSourceDto>,
}

/// The account a declaration resolved to, named as the owner named it.
///
/// The identifier with the title beside it, because a caller that declared an
/// account by the number its bank prints has no way to check it reached the
/// right one — and the rows it is about to send have to carry this `id`. Sending
/// it back is what lets the whole import be walked without a directory read:
/// what the caller sends is what its statement prints, and what it copies into
/// the rows is what this response just handed it.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DeclaredAccountDto {
    pub id: Uuid,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub institution: Option<String>,
}

/// Rows fed into a session.
///
/// The same shape the conclusive route takes, and deliberately so: a session is
/// not a second intake vocabulary, it is the same rows held rather than recorded.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AddImportRowsRequest {
    pub operations: Vec<OperationDto>,
}

/// A session as the owner reads it.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ImportSessionDto {
    pub session: Uuid,
    /// `open`, `committed` or `abandoned` — the whole life of a session, and
    /// what ending one costs.
    ///
    /// A session is opened, fed rows from one or more sources, questioned,
    /// answered, and then either committed or abandoned. It is **not a database
    /// transaction**: answering a question can take the owner days, nothing is
    /// held open in the machine meanwhile, and what is durable is the session
    /// itself — an `open` session outlives every process that has read it.
    ///
    /// `committed` is the one moment its rows become facts, all of them at
    /// once. `abandoned` leaves the journal **exactly as it was**: there is
    /// nothing to retract, because nothing was ever recorded. That is the whole
    /// difference between changing your mind before a commit and correcting a
    /// fact after one — the first costs nothing, and the second is a retraction
    /// that every report the owner has already read will stop counting.
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub import: Option<Uuid>,
    pub opened_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<String>,
    /// Where to read what committing this session would do, before it does it.
    ///
    /// A path on the session rather than a line of prose somewhere, and the
    /// reason is that the action queue **cannot** carry it. An item's target is
    /// an `OperationKey` resolved through `ActionCatalog::from_openapi`, which
    /// requires an `application/json` request schema of every key it registers;
    /// `assess_import_session` is a GET with no request body, so registering it
    /// would fail the catalog build at start-up rather than lead anybody
    /// anywhere. A client that reads `target` as its map of what to call could
    /// never have been brought here by any action, however the queue was worded.
    ///
    /// The cost was not theoretical. A reviewer ran a whole import without
    /// finding this route and wrote out, as a wishlist, the seven sections it
    /// already answers. Nothing named it: not the queue, not the session
    /// responses, and not the commit route, which takes a `revision` whose only
    /// source is this answer.
    ///
    /// It is here rather than on one response because `ImportSessionDto` is what
    /// the open response, the list, the session contents, the commit outcome and
    /// the assessment itself are all built from, so one field puts the route in
    /// front of every client that holds a session at all. It is valid whatever
    /// the state: `plan_session` reads a committed or abandoned session as
    /// readily as an open one, and what it would have recorded is exactly what a
    /// caller asks about after the fact.
    pub assessment: String,
    /// The account the declaration named, resolved.
    ///
    /// Present on the response that opened the session, and absent everywhere
    /// else. The session does now record which account it was declared for —
    /// that is what lets it refuse a row for another one — but this field
    /// carries the account's title beside its identifier, and the title comes
    /// from the directory, not from the session. Filling it in on the list
    /// would put a directory read behind a route that reads no accounts, to
    /// answer a question the open response has already answered and the
    /// refusal answers again when it matters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<DeclaredAccountDto>,
}

impl ImportSessionDto {
    #[must_use]
    pub fn from_domain(session: &ImportSessionView) -> Self {
        Self {
            session: session.id.inner(),
            state: session.state.code().to_owned(),
            source: session.source.map(|id| id.inner()),
            import: session.import.map(|id| id.inner()),
            opened_at: session.opened_at.clone(),
            closed_at: session.closed_at.clone(),
            assessment: format!("/v1/import-sessions/{}/assessment", session.id.inner()),
            account: None,
        }
    }
}

/// A session in the list, with how much it holds.
///
/// **This is the other half of `iaam-8ano`.** The list used to return headers
/// only — `state`, `source`, `import`, `opened_at`, `assessment` — so finding
/// out which of the owner's sessions was still waiting on him cost one request
/// per session, and a caller had no reason to think it should make them. A
/// caller that reads a list and sees nothing outstanding concludes nothing is,
/// and for an import that had never been committed that conclusion is a second
/// import of the same statement.
///
/// The two counts are read in the same store statement as the headers, so the
/// complete answer costs what the incomplete one did.
///
/// Flattened onto [`ImportSessionDto`] rather than repeating its fields, and
/// carrying the same two names [`ImportSessionContentsDto`] carries for the
/// same two numbers: a caller that walks the list and then opens one session
/// reads `row_count` and `unanswered` in both places, meaning the same thing.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ImportSessionSummaryDto {
    #[serde(flatten)]
    pub session: ImportSessionDto,
    /// How many rows are held, conclusive and observed together.
    ///
    /// `row_count` and not `rows`, and the suffix is the whole point — the
    /// reason is written out on [`ImportSessionContentsDto::row_count`]: a
    /// plural noun reads as the list of rows, and an external client wrote
    /// `len(rows)` against such a name twice.
    ///
    /// The rows themselves are not published here, for the reason they are not
    /// published there: they are published per row, with what each would become,
    /// by `GET /v1/import-sessions/{session}/assessment`, which computes them by
    /// planning the commit. A second rendering built from the stored
    /// observations alone would be two readings of one session that can
    /// disagree.
    pub row_count: usize,
    /// How many of its questions are still waiting on the owner. Commit refuses
    /// while this is not zero.
    pub unanswered: usize,
}

impl ImportSessionSummaryDto {
    #[must_use]
    pub fn from_domain(summary: &ImportSessionSummaryView) -> Self {
        Self {
            session: ImportSessionDto::from_domain(&summary.session),
            row_count: summary.row_count,
            unanswered: summary.unanswered,
        }
    }
}

/// One question the session is waiting on.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ImportQuestionDto {
    pub question: Uuid,
    pub session: Uuid,
    /// The row in the session the question is about, and the number to send
    /// back with the answer.
    ///
    /// **Not what the owner is told.** He recognises a line by the day the
    /// source dated it and the amount it printed, with the sign it printed, and
    /// those are in the session's own reading of the row. Several rows of one
    /// month can carry the same word, name nobody and be identical in every
    /// other respect, so an owner matching questions to rows by counting down a
    /// list is eventually off by one — and a wrong answer settles the row, may
    /// become a standing rule of his, and is never asked about again.
    pub row: u32,
    /// The question in words, with the owner's own account titles in it.
    pub prompt: String,
    pub alternatives: Vec<AnswerAlternativeDto>,
    /// The owner's accounts an answer that names one may name, each with the
    /// title and institution he gave it.
    ///
    /// **This is iaam-boj4.** Two of the answers name one of his own
    /// accounts, and the question used to say only `needs_account: true`. A
    /// client answering one therefore had to call `GET /v1/accounts` and join —
    /// the last identifier on the import path it had to fetch instead of copying
    /// out of the response it was answering. The list is here so that the answer
    /// is a copy.
    ///
    /// `id` is what `POST …/answer` takes; `title` and `institution` are what
    /// the owner reads. The asymmetry is `docs/api/conventions.md` §3.3 and not
    /// an oversight: output is read by a person deciding something and must be
    /// legible, input is composed by a machine and must be unambiguous.
    ///
    /// Absent when it is empty, which happens for three different reasons the
    /// rest of the answer already tells apart: the question is answered
    /// (`answered_at` is set); no alternative it offers names an account (every
    /// `needs_account` is false); or the owner holds no account other than the
    /// one the row is already on — an account is not the other side of itself,
    /// so it is never its own candidate.
    ///
    /// [`AnswerAlternativeDto`] was deliberately not extended instead. Its own
    /// doc comment draws the line: it answers "what may be said to this
    /// question", and it is published by the ingest verdict and the held row as
    /// well, neither of which has read the owner's accounts. Repeating one list
    /// under each of two alternatives would also publish the same fact twice in
    /// one response.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<AccountCandidateDto>,
    pub asked_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answered_at: Option<String>,
    /// What became of the chance to turn this answer into a standing rule.
    ///
    /// Always present, `unanswered` included, because an absent field is what
    /// this replaced and what it could not say.
    pub generalisation: QuestionGeneralisationDto,
    /// The other rows this same call settled, because the answer said it
    /// reached them.
    ///
    /// **A property of the call and not of the question**, which is why it is
    /// absent everywhere a question is merely read: nothing is stored saying
    /// which answer settled which row, deliberately — the rows were settled by
    /// the owner's one decision and each of them records that decision, not a
    /// pointer to a sibling. What a reader of the session sees afterwards is
    /// what is true afterwards: several rows, each answered.
    ///
    /// Absent when the answer reached only its own row, which is the default and
    /// was the only behaviour before one answer could reach a set. Present and
    /// non-empty, it is what the caller must tell the owner: he decided one row
    /// and these were decided with it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also_settled: Vec<AlsoSettledDto>,
    /// What settled this row without the owner ever answering the question.
    ///
    /// **Absent means the question is his to answer, or he answered it**
    /// (`iaam-m2oi`). Which of the two is said by `answered_at`, and this field
    /// deliberately does not repeat it: the two ways a question stops waiting
    /// are «he spoke» and «something else settled it», and only the second needs
    /// a word, because the first is what a reader already assumes.
    ///
    /// **Why it is published at all.** `answered_at` was the only thing a client
    /// had to go on, and it says whether he answered — not whether anything
    /// still needs him to. A standing rule of his settles the row and writes
    /// nothing on the question, so a client that read the absence of
    /// `answered_at` as work outstanding put a decision to him that his own
    /// earlier decision had already made. That is the wall the offered rule
    /// exists to pull down, still standing after he pulled it down.
    ///
    /// A client showing the owner what is left to do shows the questions with no
    /// `answered_at` **and** no `settled_without_answer`; `unanswered` on the
    /// session counts exactly those.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_without_answer: Option<QuestionSettlementDto>,
}

/// Why a question stopped waiting on the owner without him answering it.
///
/// **The word is the same word the assessment puts on the row** — a standing
/// rule of his, his account directory, the source's own assertion, or another
/// row of this session that already records the movement — and it is deliberately
/// not a vocabulary of this surface's own. `settled_by` on a planned fact and
/// `reason` on a settled row publish the same codes from the same two
/// enumerations, so a caller that reads a session's questions and its assessment
/// reads one determination twice rather than two that can disagree about the
/// same row.
///
/// `explanation` carries it in words, because a code is an identifier and
/// decision 0035 has anything published to be read out to him carry what he can
/// read beside one.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct QuestionSettlementDto {
    /// `rule`, `directory`, `source_asserted`, `answered`,
    /// `answered_minting_rule`, `one_account_two_instruments` or
    /// `second_leg_of_one_movement`.
    ///
    /// Which of them can appear depends on what is being described, and the
    /// difference is not a gap:
    ///
    /// - on a question, `settled_without_answer` exists for the questions with
    ///   no `answered_at`, so neither `answered` nor `answered_minting_rule`
    ///   ever reaches it — the question says that about itself;
    /// - on a line of a forecast, both answered words are available, because
    ///   there the question is what settles the line rather than why it stopped
    ///   waiting. They differ in what the line belongs to: under
    ///   `answered_minting_rule` the answer also became a standing rule, so the
    ///   line is one of the group that rule files.
    ///
    /// `concluded` reaches neither: a caller that submitted a finished
    /// operation raises no question, and a forecast is never tested against
    /// such a line.
    pub code: String,
    /// The same determination in a sentence, to be read out to the owner.
    pub explanation: String,
}

impl QuestionSettlementDto {
    #[must_use]
    pub fn from_domain(settlement: &QuestionSettlement) -> Self {
        Self {
            code: settlement.code().to_owned(),
            explanation: settlement.describe().to_owned(),
        }
    }
}

/// One row an answer reached beyond the question it was asked about.
///
/// The row and its question, and nothing else. The full question is not repeated
/// here: it is the same prompt, the same alternatives and the same answer as the
/// one being answered — that is what «the same decision» means — and printing
/// each of them again would make one response carry fifty copies of one
/// sentence. What differs between them is which row and which question, so that
/// is what this carries, and either is enough to read one back.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AlsoSettledDto {
    pub row: u32,
    pub question: Uuid,
}

/// Whether a standing rule stands for this answer, and if not, what would make
/// one.
///
/// **This replaces the bare `rule` identifier**, which could be absent for two
/// unrelated reasons and said which only by not being there: the row offered
/// nothing a matcher could match on, or the answer route deliberately left the
/// rule for the separate operation. A client can tell those states apart from
/// `generalisation`, and the owner reading the session back can see the exact
/// proposal without reconstructing it.
///
/// So the identifier moved inside an object that names its own state. Four
/// words, and the reader never has to reason about an absence:
///
/// - `recorded` — the answer created a rule, and `rule` names it;
/// - `available` — a rule was possible and none was written by the answer route.
///   `proposal` is that rule, in the exact body `POST /v1/classification-rules`
///   takes; the separate operation is reversible and carries the actor;
/// - `impossible` — no rule can be built from this row under any token. A
///   matcher that asks nothing matches nothing, and an "everything" rule would
///   silently reclassify the portfolio. There is no call that changes this;
/// - `does_not_generalise` — the row could have grounded a rule and the answer
///   is not one to keep. `between_own_accounts` says the statement did not hold
///   the other side of this line, which is a fact about this line: kept as a
///   standing decision it would file every later line of the same shape as
///   unplaceable, including the ones whose other half the next statement does
///   hold. Nothing is published to adopt, because there is nothing here that
///   should stand;
/// - `unanswered` — he has not answered it, so there is no answer to generalise.
///   Not the same as «it is still waiting on him»: a standing rule of his may
///   have settled the row already, which `settled_without_answer` says and this
///   word does not, because a rule that settles a row is not something the row
///   generalised into.
///
/// `available` carrying the rule rather than only the word is the point. An
/// agent that settles a hundred rows correctly and leaves the owner to
/// reconstruct a hundred matchers from the rows has made the honest path the
/// expensive one; here he copies one object per question and sends it.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct QuestionGeneralisationDto {
    /// `recorded`, `available`, `impossible`, `does_not_generalise` or
    /// `unanswered`.
    pub state: String,
    /// The rule the answer created. Present exactly when `state` is `recorded`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<Uuid>,
    /// The rule this answer would generalise into, ready to be posted to
    /// `POST /v1/classification-rules` as it stands. Present exactly when
    /// `state` is `available`.
    ///
    /// **Its condition asks about one thing**, and which one is decided in this
    /// order: the counterparty the row named; failing that, the word the source
    /// filed the operation under; failing both, the description. Never all
    /// three at once. `RuleMatcherDto` joins the members that are present with
    /// **and**, so a condition built from every field the row printed
    /// recognises that row and almost nothing else — a rule that settles one
    /// line while reading like a rule that settles a month.
    ///
    /// **Say what the condition asks about**, not only that a rule is
    /// available. That is the part the owner may want to change before he sends
    /// it: a wider condition settles more rows next month and can settle one of
    /// them wrongly, and weighing the saving against that is his and nobody
    /// else's. He can see, change and retire the rule afterwards, in his own
    /// vocabulary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<ClassificationRuleRequest>,
}

impl QuestionGeneralisationDto {
    #[must_use]
    pub fn from_domain(generalisation: &Generalisation) -> Self {
        let (rule, proposal) = match generalisation {
            // The identifier is read leniently, exactly as it was before it
            // moved inside this object: a stored value that will not parse
            // costs the reader the identifier, and the state word still says
            // truthfully that a rule was written.
            Generalisation::Recorded { rule } => (Uuid::parse_str(rule).ok(), None),
            Generalisation::Available { matcher, outcome } => (
                None,
                Some(ClassificationRuleRequest {
                    matcher: RuleMatcherDto::from_domain(matcher),
                    outcome: ClassifiedAsDto::from_domain(classified_as(*outcome)),
                    replaces: None,
                }),
            ),
            Generalisation::Impossible
            | Generalisation::Unanswered
            | Generalisation::DoesNotGeneralise => (None, None),
        };
        Self {
            state: generalisation.code().to_owned(),
            rule,
            proposal,
        }
    }
}

impl ImportQuestionDto {
    /// The question the caller addressed, carrying what its answer also settled.
    ///
    /// The one conversion the answering route uses, so the reach and the
    /// question it belongs to are rendered together and a route cannot publish
    /// one without the other.
    #[must_use]
    pub fn from_answered(answered: &AnsweredQuestions) -> Self {
        Self {
            also_settled: answered
                .also_settled
                .iter()
                .map(|also| AlsoSettledDto {
                    row: also.view.row,
                    question: also.view.id.inner(),
                })
                .collect(),
            ..Self::from_domain(&answered.asked)
        }
    }

    /// Rendered from the pair the scenario built, not from the store's view
    /// alone.
    ///
    /// The candidates arrive already paired with their titles, so this function
    /// copies and never looks an account up — `docs/api/conventions.md` §3.4.
    /// Reading the directory here would be a second reading of the store, and
    /// the prompt beside it already names accounts out of the first.
    #[must_use]
    pub fn from_domain(asked: &AnswerableQuestion) -> Self {
        let question = &asked.view;
        Self {
            question: question.id.inner(),
            session: question.session.inner(),
            row: question.row,
            prompt: question.prompt.clone(),
            // The one reader of a stored alternatives list, shared with the
            // session's assessment: four publishers reading one string four
            // ways is four chances for a surface to offer a word the answer
            // route then refuses (`iaam-ulib`).
            alternatives: stored_alternatives(question)
                .into_iter()
                .map(AnswerAlternativeDto::from_domain)
                .collect(),
            accounts: asked
                .accounts
                .iter()
                .map(|candidate| AccountCandidateDto {
                    id: candidate.id.inner(),
                    title: candidate.title.clone(),
                    institution: candidate.institution.clone(),
                })
                .collect(),
            asked_at: question.asked_at.clone(),
            answered_at: question.answered_at.clone(),
            generalisation: QuestionGeneralisationDto::from_domain(&asked.generalisation),
            // Empty here and filled only by [`Self::from_answered`]: reading a
            // question back says nothing about which call settled it.
            also_settled: Vec::new(),
            settled_without_answer: asked
                .settled_without_answer
                .as_ref()
                .map(QuestionSettlementDto::from_domain),
        }
    }
}

/// One result for one answer in an import-session answer batch.
///
/// The flattened verdict keeps this response in the family of the other
/// per-element batch responses. The full question is carried beside it because
/// an applied answer's single-route response says whether it minted a standing
/// rule or left that decision for the separate reversible operation; a bare
/// `VerdictDto` would lose that distinction.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ImportAnswerVerdictDto {
    #[serde(flatten)]
    pub verdict: VerdictDto,
    /// The exact single-question success body for an applied answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question: Option<ImportQuestionDto>,
    /// The exact single-question error body for a refused answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ApiError>,
}

impl ImportAnswerVerdictDto {
    #[must_use]
    pub fn accepted(row: usize, question: ImportQuestionDto) -> Self {
        Self {
            verdict: VerdictDto {
                row,
                verdict: VerdictCodeDto::Provisional,
                event_id: None,
                of_event_id: None,
                level: None,
                field: None,
                expected: None,
                actual: None,
                detail: Some(format!(
                    "import question {} was answered",
                    question.question
                )),
                account_id: None,
                dimension: None,
                session_id: None,
                question_id: None,
                alternatives: None,
            },
            question: Some(question),
            error: None,
        }
    }

    #[must_use]
    pub fn rejected(row: usize, error: ApiError) -> Self {
        Self {
            verdict: VerdictDto {
                row,
                verdict: VerdictCodeDto::Rejected,
                event_id: None,
                of_event_id: None,
                level: None,
                field: None,
                expected: None,
                actual: None,
                detail: Some(error.message.clone()),
                account_id: None,
                dimension: None,
                session_id: None,
                question_id: None,
                alternatives: None,
            },
            question: None,
            error: Some(error),
        }
    }
}

/// One question answer in a batch, with the question identifier that the
/// single-question route takes in its path.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct AnswerImportQuestionBatchItem {
    pub question: Uuid,
    #[serde(flatten)]
    pub answer: AnswerImportQuestionRequest,
}

/// Answers for one import session.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct AnswerImportQuestionsBatchRequest {
    pub answers: Vec<AnswerImportQuestionBatchItem>,
}

/// Everything a session holds.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ImportSessionContentsDto {
    #[serde(flatten)]
    pub session: ImportSessionDto,
    /// How many rows are held, conclusive and observed together.
    ///
    /// `row_count` and not `rows`, and the suffix is the whole point: a plural
    /// noun standing beside `questions`, which is a list of one row's worth of
    /// thing each, reads as the list of rows — an external client wrote
    /// `len(rows)` against it twice before reading this sentence. A name a
    /// client can be wrong about is worse than an ugly one it cannot.
    ///
    /// The rows themselves are deliberately not published here. They are
    /// published, per row and with what each would become, by
    /// `GET /v1/import-sessions/{session}/assessment`, and that route computes
    /// them by planning the commit. A second rendering built from the stored
    /// observations alone would call a row `held` that the assessment calls
    /// unreadable, and two readings of one session that can disagree is the
    /// defect the single-planner design exists to prevent.
    pub row_count: usize,
    /// Every question, answered and unanswered.
    pub questions: Vec<ImportQuestionDto>,
    /// How many are still waiting on the owner. Commit refuses while this is
    /// not zero.
    ///
    /// **Not the number of questions with no answer recorded** (`iaam-m2oi`).
    /// That is what it used to count, and the two came apart the moment the
    /// owner adopted a rule the session offered him: the rule settled the rows,
    /// the questions kept their empty `answered_at`, and this figure went on
    /// naming a wall that was no longer there while the commit went on refusing
    /// over it. It counts the questions this session's own reading cannot settle
    /// — the ones with no `answered_at` and no `settled_without_answer` — which
    /// is the set the commit actually refuses over.
    pub unanswered: usize,
    /// The control sections the source printed, as the session holds them.
    ///
    /// Empty is the ordinary state of a session fed by a converter that reads
    /// only rows, and it is worth reading back: a caller that stated figures and
    /// finds none here transcribed them onto a different session.
    pub control_figures: Vec<ControlSectionDto>,
}

/// The owner's answer to one question.
///
/// `answer` is one of the words the question published in its alternatives.
/// `account` is required by exactly the two that name one, and refused by the
/// rest: an answer carrying an account the question does not take is a caller
/// mistake worth naming rather than ignoring. `origin` and `income_kind` follow
/// the same rule for the one answer each of them takes.
///
/// The refusal is the point rather than tidiness. An LLM client resends fields
/// it no longer needs, and a superfluous `account` beside `received` is the
/// signature of a caller that believes it answered `received_from_own_account`
/// — the difference between money arriving from outside the perimeter and money
/// arriving from another of the owner's own accounts. Accepting it would settle
/// the row as the answer it did not mean, silently, and every report would then
/// be computed from that.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AnswerImportQuestionRequest {
    pub answer: String,
    /// How far this answer reaches: `this_row`, or
    /// `every_like_row_in_this_session`.
    ///
    /// **This is `iaam-q5og`, and it settles rows — it writes no rule.** The
    /// wider word answers every question still open in **this session** that is
    /// the same decision: the same question, raised about rows the source stated
    /// the same direction for. Those rows are published as `alike` on the
    /// session's assessment, so what the word reaches is readable before it is
    /// sent. It claims nothing about a statement nobody has imported yet, and it
    /// does not turn an agent's answer into a standing rule through this
    /// answer route — the separate `POST /v1/classification-rules` operation is
    /// reversible and carries the actor after the owner decides.
    ///
    /// Absent means `this_row`, which is what this call has always done, so a
    /// client that says nothing settles exactly the row it addressed.
    ///
    /// The wider word is refused whole rather than in part. If the answer cannot
    /// be recorded for one of the rows it would reach — the commonest case is an
    /// answer naming one of the owner's accounts which another of those rows is
    /// itself on — nothing is written and the refusal names the row. Settling
    /// the rest and dropping that one would be an import that files what it can
    /// and says nothing about what it could not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settles: Option<String>,
    /// The owner's account on the other side, for `sent_to_own_account` and
    /// `received_from_own_account` only. Required by those two, refused by every
    /// other answer.
    ///
    /// `between_own_accounts` is the third own-account word and takes none, on
    /// purpose: it is the answer for the row whose far side the owner knows to
    /// be his and cannot name. Sending an account beside it is refused rather
    /// than read as one of the two above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<Uuid>,
    /// Where a fee came from, for the `fee` answer only. Refused on the other
    /// seven; optional on `fee` itself, where absence means the origin was not
    /// stated and the fee is recorded as `other` rather than as a guess.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<FeeOriginDto>,
    /// Which earning this was, for the `income` answer only. Refused on the
    /// other seven.
    ///
    /// Optional on `income` itself, where absence means the owner named no kind
    /// and the journal records none (§4.9). **Naming one is the only way an
    /// observation ever carries an earning's kind**: the row is what the source
    /// stated, and a bank's own category word is the source's, not a claim that
    /// the arrival was a coupon. Before this field existed, every observation
    /// resolved as income reached the journal with no kind at all, while a
    /// converter reading the same statement supplied one — which is the half of
    /// `iaam-7l7v` that is not about refunds, and the reason an agent that
    /// deferred to the server produced the poorer journal.
    ///
    /// An answer given under the owner's own token also becomes a classification
    /// rule, and the kind travels with it, so the next statement's rows are
    /// settled with the same word rather than asked about again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub income_kind: Option<IncomeKindDto>,
}

impl AnswerImportQuestionRequest {
    /// How far the caller said this answer reaches.
    ///
    /// A rejection rather than a fall back to the narrow word, for
    /// `FarSide::parse`'s reason: a caller that meant to settle fifty rows and
    /// misspelt the word must be told, not silently read as having settled one.
    /// The opposite mistake is worse still — reading an unknown word as the
    /// wider one would settle rows on a typo.
    pub fn to_reach(&self) -> Result<AnswerReach, Rejection> {
        match self.settles.as_deref() {
            None | Some("this_row") => Ok(AnswerReach::ThisRow),
            Some("every_like_row_in_this_session") => Ok(AnswerReach::EveryLikeRowInThisSession),
            Some(other) => Err(Rejection {
                field: "settles".to_owned(),
                expected: "this_row or every_like_row_in_this_session".to_owned(),
                actual: other.to_owned(),
            }),
        }
    }

    /// Conversion to the owner's decision.
    ///
    /// The account is checked here rather than deeper: a missing one is a
    /// malformed answer, and a superfluous one is a caller that believes it
    /// answered something else.
    ///
    /// Both checks read [`AnswerShape`] rather than re-listing which answers
    /// take what. The list already exists — it is what a question publishes in
    /// its alternatives — and a second copy here would eventually admit a field
    /// the published alternative said nothing about.
    pub fn to_domain(&self) -> Result<Answer, Rejection> {
        let account = self.account.map(AccountId);
        let answer = match self.answer.as_str() {
            "sent_to_own_account" => Answer::SentToOwnAccount {
                to: account.ok_or_else(|| self.missing_account())?,
            },
            "received_from_own_account" => Answer::ReceivedFromOwnAccount {
                from: account.ok_or_else(|| self.missing_account())?,
            },
            "paid" => Answer::Paid,
            "received" => Answer::Received,
            "fee" => Answer::Fee {
                origin: self
                    .origin
                    .map_or(FeeOrigin::Other, FeeOriginDto::to_domain),
            },
            "income" => Answer::Income {
                kind: self.income_kind.map(IncomeKindDto::to_domain),
            },
            "refund" => Answer::Refund,
            "between_own_accounts" => Answer::BetweenOwnAccounts,
            other => {
                return Err(Rejection {
                    field: "answer".into(),
                    expected: "sent_to_own_account, received_from_own_account, \
                               between_own_accounts, paid, received, fee, income or refund"
                        .into(),
                    actual: other.to_owned(),
                });
            }
        };
        // A field the answer does not take, refused rather than dropped. The
        // answer word is validated first, so the refusal can name the answer the
        // caller actually gave instead of guessing at what it meant.
        let shape = answer.shape();
        if let Some(superfluous) = self.account.filter(|_| !shape.needs_account()) {
            return Err(Rejection {
                field: "account".into(),
                expected: format!("no account: the `{}` answer names none", shape.code()),
                actual: superfluous.to_string(),
            });
        }
        if let Some(superfluous) = self.origin.filter(|_| shape != AnswerShape::Fee) {
            return Err(Rejection {
                field: "origin".into(),
                expected: format!(
                    "no origin: only the `{}` answer carries one",
                    AnswerShape::Fee.code()
                ),
                actual: wire_word(superfluous),
            });
        }
        // Refused on `refund` as firmly as on `paid`, and that pair is the one
        // worth naming: a client that meant "the money came back" and sent an
        // earning's kind beside it has confused a return with an earning, which
        // the reports keep in opposite columns.
        if let Some(superfluous) = self.income_kind.filter(|_| shape != AnswerShape::Income) {
            return Err(Rejection {
                field: "income_kind".into(),
                expected: format!(
                    "no income kind: only the `{}` answer carries one",
                    AnswerShape::Income.code()
                ),
                actual: wire_word(superfluous),
            });
        }
        Ok(answer)
    }

    fn missing_account(&self) -> Rejection {
        Rejection {
            field: "account".into(),
            expected: "the owner's account this answer names".into(),
            actual: "absent".into(),
        }
    }
}

/// The word a serialisable value goes over the wire as.
///
/// Read back out of `serde` rather than written out again beside the type: a
/// rejection must name the value the caller sent, and a hand-copied list of
/// wire words drifts from the `rename_all` that produces them.
fn wire_word<T: Serialize>(value: T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|json| json.as_str().map(str::to_owned))
        .unwrap_or_else(|| "a value".to_owned())
}

/// What committing a session wrote.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ImportCommitDto {
    #[serde(flatten)]
    pub session: ImportSessionDto,
    /// The reading of the session this commit was planned from. A caller that
    /// sent one has it echoed; a caller that sent none learns what it wrote.
    pub revision: String,
    /// A verdict per held row, in the order the rows were fed.
    pub rows: Vec<VerdictDto>,
    /// The journal events the source's own control section became.
    ///
    /// Written at the same commit as the rows and reported apart from them,
    /// because `rows` is a verdict per row read by position and an assertion is
    /// not any row's outcome. Empty where the source stated no control section.
    ///
    /// This is the reconciliation the owner would otherwise have had to make
    /// separately, already made: the figures are in the journal, dated to the
    /// end of the period they speak about, and every later reconciliation report
    /// compares them with what the rows actually came to.
    pub control_assertions: Vec<RecordedEventDto>,
    /// What this commit was handed and did not take, written into the journal.
    ///
    /// One `import_coverage_gap` event per account and stated interval, naming
    /// the rows the commit declined and what each of them would have moved.
    /// Empty on the ordinary import, which declines nothing.
    ///
    /// **Not a statement about the document.** This system never sees the
    /// document; it receives the rows a client chose to send, and a field
    /// saying what the statement contained would republish the client's word as
    /// the server's knowledge. What a gap records is the other half: the rows
    /// this server was given and refused, which is a fact it owns.
    ///
    /// What it buys is that reconciliation cannot afterwards *confirm* the
    /// dimensions those rows would have moved on the strength of this import.
    /// The commit was still allowed — a batch that does not add up commits with
    /// `accept_control_mismatch` — and this is what keeps that permission from
    /// turning into a confirmation.
    ///
    /// Empty also where the source printed no control section: a gap is dated
    /// and scoped by an interval, and the only interval this server has been
    /// told about is the one printed beside the rows. Deriving one from the
    /// rows it could read would claim an interval nobody stated.
    pub coverage_gaps: Vec<RecordedEventDto>,
}

/// One journal event a commit wrote, or found already written.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RecordedEventDto {
    /// `inserted` or `duplicate`.
    ///
    /// `duplicate` is the ordinary answer to re-importing a statement whose
    /// control section the journal already holds: the same source stating the
    /// same figure for the same account and period is one fact, not two.
    pub outcome: String,
    pub event: Uuid,
}

impl RecordedEventDto {
    #[must_use]
    pub fn from_domain(recorded: &Recorded) -> Self {
        match recorded {
            Recorded::Inserted { id } => Self {
                outcome: "inserted".to_owned(),
                event: id.inner(),
            },
            Recorded::Duplicate { existing } => Self {
                outcome: "duplicate".to_owned(),
                event: existing.inner(),
            },
        }
    }
}

/// One row a session is holding.
///
/// Deliberately not a [`VerdictDto`]. A verdict answers "what was recorded", and
/// the answer for every row a session holds is "nothing, yet" — which is not
/// `quarantined`, whose published meaning is that no fact *could* be written
/// from the row. A held row will be written, at commit and at no other moment.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ImportRowDto {
    /// The row's position in the session, one-based, in submission order.
    ///
    /// **Not a line of any file** (`iaam-f6y4`). The session counts what it was
    /// handed; a document's own line is `locator`, published beside this number
    /// on every record when a document is read, and a record the reader refused
    /// advances the line and not this. See `SourceDocumentRowDto.row`.
    pub row: u32,
    /// `held`, `needs_classification`, `settled` or `rejected`.
    pub state: String,
    /// Why the row will produce no fact, for `settled`. A code from a closed
    /// list, matching the `detail` its commit verdict will carry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The same determination in words.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
    /// The question this row raised, for `needs_classification`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alternatives: Option<Vec<AnswerAlternativeDto>>,
    /// Why the row could not be read, for `rejected`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual: Option<String>,
}

impl ImportRowDto {
    #[must_use]
    pub fn from_domain(held: &HeldRow) -> Self {
        let base = Self {
            row: held.row(),
            state: String::new(),
            reason: None,
            explanation: None,
            question_id: None,
            prompt: None,
            alternatives: None,
            field: None,
            expected: None,
            actual: None,
        };
        match held {
            HeldRow::Held { .. } => Self {
                state: "held".to_owned(),
                ..base
            },
            HeldRow::Questioned { asked } => Self {
                state: "needs_classification".to_owned(),
                question_id: Some(asked.question.inner()),
                prompt: Some(asked.prompt.clone()),
                alternatives: Some(
                    asked
                        .alternatives
                        .iter()
                        .copied()
                        .map(AnswerAlternativeDto::from_domain)
                        .collect(),
                ),
                ..base
            },
            // A state of its own, and never `held`: `held` promises a fact at
            // commit, and this row will produce none — correctly, so it is not
            // `rejected` either.
            HeldRow::Settled { reason, .. } => Self {
                state: "settled".to_owned(),
                reason: Some(reason.code().to_owned()),
                explanation: Some(reason.describe().to_owned()),
                ..base
            },
            HeldRow::Rejected { rejection, .. } => Self {
                state: "rejected".to_owned(),
                field: Some(rejection.field.clone()),
                expected: Some(rejection.expected.clone()),
                actual: Some(rejection.actual.clone()),
                ..base
            },
        }
    }
}

// ---------------------------------------------------------------------------
// The import assessment (iaam-k1xa) and transfer pairing (iaam-3ul2)
// ---------------------------------------------------------------------------

/// Commit a session, optionally against the reading the caller approved.
///
/// `revision` is the stamp the assessment carried. Sent, a commit whose plan no
/// longer matches it is refused: the rows, the answers or the owner's directory
/// changed between the reading and the writing, so what would be recorded is not
/// what was approved. Omitted, the commit proceeds and the answer says which
/// revision it wrote under.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct CommitImportSessionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// Record the rows even though they do not add up to the control figures the
    /// source printed for itself.
    ///
    /// Absent or `false`, such a commit is refused, and the refusal names every
    /// figure that disagrees with both numbers and the difference. `true` is a
    /// sentence the caller had to write after reading them: a source's own
    /// control section can be wrong, and this is how a batch is recorded anyway.
    ///
    /// It changes nothing about what is written. The figures are recorded as
    /// assertions either way, so a disagreement the caller accepted is in the
    /// journal, and reconciliation reports it as `discrepant` for as long as it
    /// stands.
    #[serde(default)]
    pub accept_control_mismatch: bool,
}

/// The control figures a source printed for itself, as the caller transcribed
/// them.
///
/// One statement, one interval: `from` and `to` are the period every figure in
/// the call is about, because a control section belongs to the document it is
/// printed on. A session importing two statements states them in two calls.
///
/// Every figure is optional and separately so. Absent means the source did not
/// print it — never zero (§4.9): a zero is a figure a statement does print, and
/// substituting one for silence would manufacture a mismatch.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct StateImportControlFiguresRequest {
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub from: Date,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub to: Date,
    pub figures: Vec<StatedControlFiguresDto>,
}

/// What one statement printed about one account in one currency.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct StatedControlFiguresDto {
    pub account: Uuid,
    pub currency: CurrencyDto,
    /// What the account held before the first row of the period, as a decimal
    /// string. May be negative: §11 says an overdrawn account is a valid state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opening: Option<String>,
    /// What it held after the last one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closing: Option<String>,
    /// Everything that arrived over the period, as a **positive** decimal
    /// string: a turnover carries no sign, the side does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub debit_turnover: Option<String>,
    /// Everything that left, as a positive decimal string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_turnover: Option<String>,
}

/// A control section as the session holds it.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ControlSectionDto {
    pub account: Uuid,
    pub currency: CurrencyDto,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub period_from: Date,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub period_to: Date,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opening: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closing: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub debit_turnover: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credit_turnover: Option<String>,
}

impl ControlSectionDto {
    #[must_use]
    pub fn from_domain(section: &ControlSection) -> Self {
        let rendered = |amount: Option<PostedMinor>| {
            amount.map(|amount| minor_amount(amount.raw(), section.currency))
        };
        Self {
            account: section.account.inner(),
            currency: CurrencyDto::from_domain(section.currency),
            period_from: section.period.from,
            period_to: section.period.to,
            opening: rendered(section.opening),
            closing: rendered(section.closing),
            debit_turnover: rendered(section.debit_turnover),
            credit_turnover: rendered(section.credit_turnover),
        }
    }
}

/// The batch, checked against the control figures its own source printed.
///
/// The one section of an assessment that compares two numbers rather than
/// describing one. `mismatched_figures` is a fact about the whole comparison
/// rather than about any row of it, which is why this is an object and not a
/// bare array (conventions §1).
///
/// An empty `comparisons` says the source stated no control section and the
/// rows were compared with nothing. That is not the same answer as «they
/// agreed», and an import that could not be checked must not read like one that
/// passed.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ControlReconciliationDto {
    pub comparisons: Vec<ControlComparisonDto>,
    /// How many stated figures disagree with the rows. A figure that could not
    /// be checked is not one of them: §10.4 keeps «nothing to compare against»
    /// apart from «the numbers do not match».
    pub mismatched_figures: usize,
    /// How many rows the intervals the source stated do not cover — dated
    /// outside one, or carrying no date to be placed by.
    ///
    /// A second number beside `mismatched_figures` because it is a second kind
    /// of disagreement, and one that does **not** show up in the figures: a
    /// statement whose rows spill past its own period agrees with itself, since
    /// the same rows are folded on both sides of nothing. It refuses the commit
    /// through the same `accept_control_mismatch` flag, and for the stronger
    /// reason — a mismatch announces itself, this comes out matched.
    pub rows_outside_interval: usize,
}

/// One account and one currency: what the source said, what the rows say.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ControlComparisonDto {
    pub account: Uuid,
    pub currency: CurrencyDto,
    /// The section the source printed here. Absent where the rows moved money
    /// and nothing was stated about it — which refuses nothing, and is the
    /// difference between «it agreed» and «it was never checked».
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stated: Option<ControlSectionDto>,
    /// What the rows come to. Zero over zero rows where the source stated
    /// figures for an account and currency no row touched — which is not an
    /// absence but the answer «nothing arrived».
    pub observed: BatchTotalDto,
    /// One entry per figure the source stated. Empty where it stated none.
    pub checks: Vec<ControlCheckDto>,
    /// Whether the rows folded into `observed` fall inside the interval
    /// `stated` declares. Absent where nothing was stated: with no interval
    /// there is nothing for a row to be outside of.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fit: Option<IntervalFitDto>,
}

/// Whether the rows a comparison folded are the rows its figures are about.
///
/// The check that was missing (iaam-mnv0). Every figure of a section is
/// compared against a total, and nothing asked whether the rows in that total
/// belong to the period the section prints — so a statement whose rows spill
/// past its own period came out **matched**, the same rows folded on both sides
/// of nothing.
///
/// Not a `checks` entry, because a check is about one figure the source
/// printed and this is about the set of rows every figure was checked against.
/// A reader who sees `matched` beside a non-empty fit is being told that the
/// arithmetic came out over rows the figures do not cover, and that is a
/// different sentence from «the numbers disagree».
///
/// A row outside the interval is folded into `observed` anyway. Dropping it
/// would make the arithmetic agree by removing the row that disagrees with it;
/// what is published instead is the total as it stands and this, saying what it
/// is worth.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema)]
pub struct IntervalFitDto {
    /// Rows dated outside the interval, and folded in regardless.
    pub outside: usize,
    /// Rows carrying no date, which no interval places either way. A separate
    /// number because «I cannot tell» is not «this is not in your period».
    pub undated: usize,
    /// The earliest of the rows dated outside. Absent when none is.
    #[serde(with = "iso_date::option", skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = Date)]
    pub outside_from: Option<Date>,
    /// The latest of them. Absent when none is.
    ///
    /// Published beside `outside_from` rather than as a count alone, because a
    /// day either side of a month boundary is a posting-date convention and
    /// three months out is a converter reading the wrong file, and the reader
    /// deciding whether to record the batch anyway has to tell them apart.
    #[serde(with = "iso_date::option", skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = Date)]
    pub outside_to: Option<Date>,
}

impl IntervalFitDto {
    #[must_use]
    pub const fn from_domain(fit: IntervalFit) -> Self {
        Self {
            outside: fit.outside,
            undated: fit.undated,
            // `Option::map` is not a const function, and this conversion is
            // worth keeping const beside its neighbours.
            outside_from: match fit.span {
                Some((from, _)) => Some(from),
                None => None,
            },
            outside_to: match fit.span {
                Some((_, to)) => Some(to),
                None => None,
            },
        }
    }
}

/// One stated figure, checked — with both numbers on the page.
///
/// `observed` is printed even when the check matched. A result that said only
/// «matched» would not say what it had compared, and the whole value of this
/// section is that a reader can see the two figures that were put beside each
/// other.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ControlCheckDto {
    /// `closing_balance`, `debit_turnover` or `credit_turnover`.
    ///
    /// An opening balance is never checked and is not missing from the list: a
    /// batch holds movements, not a starting position, so there is nothing to
    /// compare one with. It is the term the closing check is built from.
    pub figure: String,
    /// `matched`, `mismatched` or `not_checked`.
    pub outcome: String,
    /// What the source stated.
    pub claimed: String,
    /// What the rows come to. Absent for `not_checked`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed: Option<String>,
    /// `claimed` minus `observed`: positive where the source sees more than the
    /// rows do. Absent for `not_checked`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta: Option<String>,
    /// Why nothing was compared, for `not_checked`: `opening_balance_not_stated`
    /// (a closing balance is checked as the opening balance plus what the rows
    /// move, and the journal's own balance is deliberately not substituted) or
    /// `accrued_interest_unknown` (a bond trade in this account and currency
    /// omitted accrued coupon interest, so cash movements cannot be compared
    /// reliably).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl ControlReconciliationDto {
    #[must_use]
    pub fn from_domain(control: &ControlReconciliation) -> Self {
        Self {
            comparisons: control
                .comparisons
                .iter()
                .map(ControlComparisonDto::from_domain)
                .collect(),
            mismatched_figures: control.mismatches(),
            rows_outside_interval: control.misplaced_rows(),
        }
    }
}

impl ControlComparisonDto {
    #[must_use]
    pub fn from_domain(comparison: &ControlComparison) -> Self {
        let currency = comparison.currency;
        Self {
            account: comparison.account.inner(),
            currency: CurrencyDto::from_domain(currency),
            stated: comparison
                .stated
                .as_ref()
                .map(ControlSectionDto::from_domain),
            observed: BatchTotalDto::from_domain(&comparison.observed),
            checks: comparison
                .checks
                .iter()
                .map(|check| ControlCheckDto::from_domain(check, currency))
                .collect(),
            fit: comparison.fit.map(IntervalFitDto::from_domain),
        }
    }
}

impl ControlCheckDto {
    #[must_use]
    pub fn from_domain(check: &ControlCheck, currency: CurrencyCode) -> Self {
        let rendered = |amount: PostedMinor| minor_amount(amount.raw(), currency);
        let base = Self {
            figure: check.figure().code().to_owned(),
            outcome: check.code().to_owned(),
            claimed: String::new(),
            observed: None,
            delta: None,
            reason: None,
        };
        match check {
            ControlCheck::Matched {
                claimed, observed, ..
            } => Self {
                claimed: rendered(*claimed),
                observed: Some(rendered(*observed)),
                ..base
            },
            ControlCheck::Mismatched {
                claimed,
                observed,
                delta,
                ..
            } => Self {
                claimed: rendered(*claimed),
                observed: Some(rendered(*observed)),
                delta: Some(rendered(*delta)),
                ..base
            },
            ControlCheck::NotChecked {
                claimed, reason, ..
            } => Self {
                claimed: rendered(*claimed),
                reason: Some(reason.code().to_owned()),
                ..base
            },
        }
    }
}

/// What an import will and will not record.
///
/// Seven sections, and they are separate because their answers can disagree: a
/// row can be interpretable and on an account no contour covers, or resolved and
/// already in the journal under its key.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ImportPlanDto {
    #[serde(flatten)]
    pub session: ImportSessionDto,
    /// The stamp to send back to the commit route.
    pub revision: String,
    pub source_inventory: SourceInventoryDto,
    pub account_resolution: AccountResolutionDto,
    pub scope_assessment: ScopeAssessmentDto,
    pub interpretation: InterpretationDto,
    /// Transfer candidates, and the cash movements nothing was proposed
    /// against — ordinarily most of the rows, and not pending work.
    pub cross_source_matching: CrossSourceMatchingDto,
    pub commit_delta: CommitDeltaDto,
    /// The rows, checked against the control figures the source printed for
    /// itself.
    pub control_reconciliation: ControlReconciliationDto,
    /// `ready`, `blocked`, `requires_owner_decision` or `does_not_reconcile`.
    pub readiness: String,
    /// Why, for everything but `ready`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub readiness_detail: Option<String>,
}

/// What the session's rows turned out to name.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SourceInventoryDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub import: Option<Uuid>,
    pub documents: Vec<String>,
    /// How many rows the session holds. A count, named so that it cannot be
    /// read as the list it sits between — `documents` above it and `accounts`
    /// below it are both lists, and `rows` between them read as a third.
    pub row_count: usize,
    #[serde(with = "iso_date::option", skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = Date)]
    pub period_from: Option<Date>,
    #[serde(with = "iso_date::option", skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = Date)]
    pub period_to: Option<Date>,
    pub accounts: Vec<Uuid>,
}

/// What the rows' accounts resolved to.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AccountResolutionDto {
    pub resolved: Vec<Uuid>,
    /// Named by a row **by identifier** and absent from the owner's directory.
    ///
    /// Identifiers, and only identifiers. A printed name that matched no
    /// account has none, so it is not here and cannot be: see `unrecognised`.
    pub missing: Vec<Uuid>,
    /// Counterparty strings naming more than one of the owner's accounts.
    pub conflicting: Vec<String>,
    /// Account names a document of this session printed that name no single
    /// account of the owner's.
    ///
    /// A fourth field rather than a widening of `missing`. `missing` is a list
    /// of identifiers because a row that named an account carried one; a string a document printed and the directory did not
    /// recognise has no identifier at all. Widening `missing` to hold both would
    /// put two kinds of thing in one slot, distinguishable only by which half of
    /// a union is filled — and a caller that reads `missing` as identifiers
    /// would either break or silently drop the entries that matter most.
    ///
    /// **The records these names came from are not in this session.** They were
    /// refused when the document was read, so no row here carries them and no
    /// figure below counts them. Reading this list as pending rows would say the
    /// commit is about to record something it will not.
    ///
    /// Empty is «every account the documents named is in the directory», and it
    /// is recomputed against the directory as it now stands: an account created
    /// since the reading removes its name from this list without the document
    /// being read again.
    pub unrecognised: Vec<String>,
}

/// Where the rows' accounts stand relative to the reporting perimeter.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ScopeAssessmentDto {
    pub in_contour: Vec<Uuid>,
    pub explicitly_outside: Vec<Uuid>,
    pub awaiting_disposition: Vec<Uuid>,
}

/// What each row was read as, and what is still unread.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct InterpretationDto {
    pub resolved: Vec<PlannedFactDto>,
    pub open_questions: Vec<OpenQuestionDto>,
    /// Standing decisions these rows offer, most-covering first.
    ///
    /// Empty where the document printed no category of its own, which is the
    /// truthful answer and not a failure: a profile names that column and stops
    /// there, so a source that prints no such column leaves nothing to offer.
    ///
    /// **Every entry here is safe to put to the owner.** A word
    /// whose rows are not one thing is in `withheld_offers` instead and never
    /// here, so a client that walks this list and relays what it finds cannot
    /// relay an offer that would file most of what it matches wrongly.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub offered_rules: Vec<OfferedRuleDto>,
    /// Words the source filed rows under that no rule is offered on, and what
    /// each of them turned out to hold. Most-covering first.
    ///
    /// **A second list rather than a flag on the first.** One word of a real
    /// export covered a large share of the document
    /// and held movements between the owner's own accounts, payments to a
    /// person, payments to a company and others at once. A rule on that word
    /// would have been wrong for most of what it matched, and the offer said
    /// nothing about it. A `mixed` flag would have been a field a client can
    /// ignore guarding the entries that must not be relayed; two lists make the
    /// safe reading the default one.
    ///
    /// **Nothing is hidden by the split.** Every row named here is in
    /// `open_questions` as well, so a client that ignores this field loses a
    /// shortcut and never a row. What it buys is the answer to «why is there no
    /// offer on the word that covers half my statement», which silence answers
    /// wrongly.
    ///
    /// The group is **not** narrowed to the direction instead: a classification
    /// rule carries no direction on purpose, so a group narrowed to one would
    /// publish a `covers` list its own `matcher` does not agree with.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub withheld_offers: Vec<WithheldOfferDto>,
    /// The owner's accounts an answer that names one may name, once for the
    /// whole assessment.
    ///
    /// **This is `iaam-7iyg`.** Two of the four questions are answered by naming
    /// one of his accounts, `alternatives[].needs_account` says which words those
    /// are, and this section said an account was required without ever saying
    /// which accounts exist — so a client working a first import of a few hundred
    /// rows made one extra call per question to learn a list identical every
    /// time.
    ///
    /// **Once here and not once per question**, which `MissingInputDto.candidates`
    /// does and this deliberately does not: a queue item is read alone and has no
    /// second item to share a list with, while this response holds every open
    /// question of the session at once. Repeating the directory under each of
    /// them would publish the owner's whole account list hundreds of times to say
    /// the same thing.
    ///
    /// **One account of this list is wrong for any given question**: the one the
    /// row is already on, because an account is not the other side of itself.
    /// `open_questions[].printed.account` says which, so the exclusion is one
    /// comparison against a value published beside the question rather than a
    /// call somewhere else. `ImportQuestionDto.accounts` still does the exclusion
    /// itself, because that response is about one row.
    ///
    /// `id` is what `POST …/answer` takes; `title` and `institution` are what the
    /// owner reads (conventions §3.3). Absent when no open question offers an
    /// answer that names an account, and when the owner holds no accounts —
    /// both statements about his directory rather than a lookup nobody made.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answer_accounts: Vec<AccountCandidateDto>,
    /// The sets these open rows form, each with what its members have in common
    /// and the one answer that settles the whole of it. Largest first.
    ///
    /// **This is `iaam-cixz`.** `open_questions[].alike` and
    /// `open_questions[].pair` publish the relation from each row to the others;
    /// nothing published the set. So a client asked what a set of rows actually
    /// **was** could list every member — the wall those fields were added to end
    /// — or invent a summary of them, which is interpreting a document with this
    /// engine's own output as the document. The one that happened was neither:
    /// it read the owner's raw statement file.
    ///
    /// Each entry says what its members agree on, how far the ones that differ
    /// run, the sentence to put to a person about the whole of it, and the word
    /// `POST …/answer` takes in `settles` to settle it in one call. A group with
    /// no answer would be the same wall in better clothes.
    ///
    /// **Once here and not once per question**, on `answer_accounts`' grounds: a
    /// group of twenty rows hung on each of its members would be published
    /// twenty times, and the field relating a question to its group is already on
    /// the question. Going the other way costs one comparison of the row against
    /// `groups[].rows`.
    ///
    /// **The word the source filed rows under is not one of these**, and that is
    /// a decision rather than an omission: it is a grouping for a *condition*,
    /// its rows raise as many decisions as they name parties, and the only call
    /// that acts on it whole is the rule route. It is published as
    /// `offered_rules` and `withheld_offers`, and a group whose members agree on
    /// the word publishes it as `common.source_category`.
    ///
    /// Absent where every open question of this session stands alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<RowGroupDto>,
}

/// One question the session is waiting on.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OpenQuestionDto {
    /// The row this question is about — its position in the session, which is
    /// what the answering call takes.
    ///
    /// **Not the line of the owner's file.** It counts what the session was
    /// handed, in submission order, and a record the reader refused takes a line
    /// of the document and no row here — so matching these numbers against the
    /// lines of a statement agrees until the first refusal and silently does not
    /// afterwards. The line is `locator`, published beside the row it became
    /// when the document was read. It is not repeated here, because a session
    /// also holds rows fed as a batch, which came from no file and have none.
    pub row: u32,
    pub question: Uuid,
    pub prompt: String,
    /// The row the question is about, as the source printed it.
    ///
    /// **This is `iaam-pm4w`.** An agent that had to show the owner what a group
    /// of questions contained — dates, amounts, directions, accounts,
    /// counterparties — recovered them from `prompt` with regular expressions,
    /// because that string was the only place they were published. Every one of
    /// them was a typed value while the question was being built.
    ///
    /// That is the act `docs/import-boundary.md` refuses one level down: a client
    /// may not interpret a document's rows, and a client re-deriving structure
    /// from prose this engine wrote is the same act with the same failure — an
    /// expression that is right today and silently wrong when the wording
    /// changes. The sentence stays, because it is what a person reads; these are
    /// what a client groups, sorts and totals by.
    ///
    /// **Not a second reading of the row.** What each row will move in the
    /// journal is published by `commit_delta` and `resolved`, computed by
    /// planning the commit — and a row with an open question is in neither, so
    /// the two never describe one row. What is here is what the **source**
    /// printed, signed as it printed it.
    ///
    /// Absent for a question whose stored row this build cannot read. One absence
    /// and not six: the values are one row, they fail together, and six optional
    /// fields would suggest a row could state its amount and not its account.
    /// Such a question keeps its `prompt` and its `alternatives` and is answered
    /// exactly as any other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub printed: Option<PrintedRowDto>,
    /// What may be said in answer, each word carrying what it decides.
    ///
    /// **This is `iaam-ulib`.** A question was published in four places and this
    /// one carried the sentence and not the words that answer it, so an agent
    /// reading this section to work through a session went hunting for the
    /// alternatives across routes — including one that does not exist — and
    /// found them on the response to a different call. A question published
    /// without its answers is not a question the reader can put to anybody.
    ///
    /// Read from what was stored when the question was asked, by the same
    /// function every other publisher reads it with, and never recomputed here:
    /// a recomputed list is what *this build* would offer for a question an
    /// older one asked, and the answer route still measures a word against the
    /// stored list.
    ///
    /// Always present. An empty list means the stored question could not be
    /// read, which the question route reports the same way.
    pub alternatives: Vec<AnswerAlternativeDto>,
    /// The other rows of this session whose question is the same decision, in
    /// row order and without this one.
    ///
    /// **This is the half of `iaam-q5og` that is not about answering.** The list
    /// above was published in row order and nothing said that two thirds of it
    /// were literal repeats, so grouping was work every caller had to invent —
    /// and the owner was read a question he had already answered.
    ///
    /// «The same decision» is the question paired with the direction the source
    /// stated for the row, not the question alone: a counterparty named on a row
    /// that arrived and on a row that left raises the same question and is two
    /// decisions, because an answer carries a direction of its own and the
    /// journal records that one.
    ///
    /// These rows are what `settles` reaches on the answering call. Empty means
    /// this decision is asked once — and it is also what a question this build
    /// can no longer read publishes, because such a question is comparable with
    /// nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alike: Vec<u32>,
    /// The other leg of one movement, where this row is one of the two.
    ///
    /// **Not `alike`, and the difference decides what an answer does.** Alike
    /// rows are the same decision about different money — twenty payments to one
    /// merchant — and answering one settles the others only if the call asks for
    /// it. A pair is **one movement**: this document printed the departure on one
    /// account and the arrival on the other, and there is one fact between them.
    /// Answering either question as a movement to or from the other row's account
    /// settles both, records one transfer from the sending side, and returns the
    /// other row under `commit_delta.settled_without_fact` with the reason
    /// `second_leg_of_one_movement`.
    ///
    /// **It is a hypothesis and it is refused by answering.** Two unrelated
    /// payments of one amount on one day have the same shape, and any answer that
    /// does not name the other row's account — «this was a payment», «this was a
    /// fee» — leaves the two rows as two rows with two questions. Nothing is
    /// suppressed or recorded because this field is present.
    ///
    /// Absent where this row's question stands alone, which is the ordinary
    /// case. The identifier is stable across readings of an unchanged session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair: Option<MirroredPairDto>,
}

/// The other leg of one movement, and the identifier the two questions share.
///
/// **Both halves, because either alone is half of what a client can say.** The
/// identifier states that two questions are one decision and does not state
/// which two, so a client that wanted to put the decision once — «rows 4 and 9
/// are the two sides of one movement» — had to scan every other open question
/// for a matching value before it could name the other row. `alike` beside it,
/// the larger relation, publishes its rows outright.
///
/// An object rather than two flat fields: the identifier and the row are one
/// statement about one relation, and splitting them across two optional fields
/// would let a client read one without the other and let a response carry half
/// of it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema)]
pub struct MirroredPairDto {
    /// The identifier both questions of this pair carry, and no other question
    /// of the session carries. Derived from the session and the two row numbers,
    /// so two readings of an unchanged session publish the same one.
    pub id: Uuid,
    /// The other row of the pair — never this question's own row. It is a row of
    /// this session, so it addresses the answering call exactly as `row` does,
    /// and its own question is in `open_questions` beside this one.
    pub row: u32,
}

/// A standing decision this session's own rows offer, before the owner is asked
/// about them one at a time.
///
/// A first import has no rules of the owner's, so every row naming a party
/// becomes a question and the answer is the same for most of them. The one field in the document that says what a row was *for* — the word
/// the institution filed it under — is transcribed by the profile and read by
/// nothing on a first import, because a standing rule is supplied by the answer
/// or by the separate classification-rule operation.
///
/// **It offers a condition and never an outcome.** What the rows have in common
/// is a fact about the document; what they *are* is the owner's. A map from an
/// institution's category to one of his classifications is refused throughout
/// this API: such a map is frozen into every fact at import, where a rule of his
/// is editable and re-runnable over rows already recorded. An offer that filled
/// in the outcome would be that map written a step later.
///
/// `matcher` is the body `POST /v1/classification-rules` takes, minus the
/// outcome the caller chooses. Sending it is a reversible call available to an
/// agent; the question remains separate because this object is a proposal, not
/// an implicit write of a standing decision.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OfferedRuleDto {
    /// The condition, in the shape the rule route takes.
    pub matcher: RuleMatcherDto,
    /// The question to put to the owner, in the two parts he is owed.
    pub question: OwnerQuestionDto,
    /// The rows of this session, in order, whose open question this condition
    /// would settle. Never empty: an offer covering nothing is not published.
    ///
    /// **Exactly the open rows `matcher` matches**, and it stays that way: a
    /// group narrowed past what the condition can express would claim rows the
    /// rule does not settle, and `POST /v1/category-rules/preview`'s answer to
    /// «what would this match» would contradict the offer beside it.
    pub covers: Vec<u32>,
    /// What those rows are, as far as the source said — one shape, always.
    ///
    /// **An offer is only made where the group is one thing**, and this is the
    /// claim being made rather than a decoration:
    /// a client can show the owner what he is deciding about without expanding
    /// the group itself, and can check the claim instead of taking it. A word
    /// whose rows disagree is in `withheld_offers`, where this field is a list.
    pub contains: RowShapeDto,
}

/// A word the source filed rows under whose rows are not one thing, and the rule
/// that is therefore not offered on it.
///
/// **This is `iaam-xchm`.** An institution files by its own purposes, and a
/// transfer word covers every transfer — inward and outward, to the owner's own
/// accounts and to other people's. The word is not the defect; what was missing
/// is that the offer said nothing about whether the group was one thing, so a
/// client could only find out by expanding the group by hand.
///
/// **An offer withheld with a reason is a fact.** An offer made on a group that
/// is not one thing is a confident recommendation to make one wrong standing
/// decision instead of many right ones, and the owner adopting it is the failure
/// the offer exists to prevent.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct WithheldOfferDto {
    /// Whose filing the word is: `source_category` where the institution filed
    /// these rows under it, `owner_category` where **you** did, in the
    /// institution's own app.
    ///
    /// **Published because `reason` would otherwise be false in one of the two
    /// cases**, and because the two words are two vocabularies: a word of yours
    /// is a decision you already took, and one of the institution's is its own
    /// way of filing its own rows. It is also the field of a condition on this
    /// ground, so it names where the word would go in a rule.
    ///
    /// `offered_rules[]` needs no such field: its `matcher` names the field it
    /// asks about, so its ground is readable off the condition itself.
    pub filed_by: String,
    /// The word these rows were filed under, verbatim, by whoever `filed_by`
    /// says filed them.
    pub filed_under: String,
    /// The rows of this session, in order, that no offer covers because of it.
    /// The union of `contains[].rows`.
    pub covers: Vec<u32>,
    /// What the word turned out to hold, largest share first. Two entries at
    /// least — one would have been an offer.
    ///
    /// This is the part a client shows. Working the group by shape is what is
    /// left when no standing decision can be offered on it, and it is not
    /// nothing: `open_questions[].alike` and the answering call's `settles`
    /// already settle many rows from one answer with no rule written at all.
    pub contains: Vec<RowShapeDto>,
    /// Why no rule is offered, in one sentence a person can read.
    ///
    /// **A statement and not a question**, so it has one part where
    /// `OwnerQuestionDto` has two: nothing is being asked and no answer of his
    /// changes anything, so a `consequence` would have to be invented — and an
    /// invented one is exactly the sentence that reads as finished while saying
    /// nothing that turns on the answer.
    pub reason: String,
}

/// What a group of rows is, as far as the source said.
///
/// **Two facts, and they are the two that decide which question a row raises.**
/// A named party with a stated direction is asked whether the far side is one of
/// the owner's accounts; an unnamed outflow is asked whether it was a fee; an
/// unnamed inflow is asked what arrived; a row with no direction is asked which
/// way it ran. So two rows of one shape raised the same question and two of
/// different shapes did not, and a third field naming the question would be the
/// same fact written twice.
///
/// **What this cannot see.** It is made of what the source stated, which is all
/// this side has. It separates rows that ran opposite ways and rows that named
/// nobody; it cannot separate a payment to a person from a payment to a company,
/// because no field of the row says which. One shape is therefore a statement
/// that the document contradicts itself nowhere, not a guarantee that the owner
/// would answer alike — the offer's own wording is his protection for the rest.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RowShapeDto {
    /// `in` or `out`, as the source stated it. Absent where it stated nothing,
    /// which is what these rows have in common and never a wildcard: the sign on
    /// the amount is not read as a direction anywhere on this path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
    /// Whether the source named a party at all. Not the party's name: two shops
    /// are one shape, and grouping by the name would be one group per shop,
    /// which is the count the offer exists to reduce.
    pub counterparty_named: bool,
    /// The rows of this shape, in order.
    pub rows: Vec<u32>,
}

/// The row one open question is about, as the source printed it.
///
/// Every value here was a typed value while the question was being built and was
/// published only joined into the sentence beside it (`iaam-pm4w`). Nothing is
/// normalised: `amount` carries the sign the source printed, `direction` is the
/// source's own word and never the sign, and an absence means the source said
/// nothing rather than that this system could not decide.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PrintedRowDto {
    /// The account whose statement the row is on — not the far side, which is
    /// what is being asked about. It is also the one entry of
    /// `interpretation.answer_accounts` that is wrong for this question.
    pub account: Uuid,
    /// What the owner calls that account.
    ///
    /// **Read this to him, and send `account` back.** The question is published
    /// to be put to a person, and an account he is asked about and cannot name
    /// is one he cannot rule on. The title never replaces the identifier: that
    /// is what the answering call takes, and no call here accepts an account by
    /// name.
    ///
    /// **`interpretation.answer_accounts` is not the join table for this.** It
    /// is published only where some open question admits an answer that names an
    /// account — a session whose questions are all «was this a fee?» publishes
    /// none of it — and it is the owner's whole directory rather than this
    /// session's accounts, so it holds nothing for a row on an account the
    /// directory does not hold.
    ///
    /// Absent for exactly that account: one a row named by identifier which the
    /// owner's directory does not hold, which `account_resolution.missing`
    /// publishes and which this section must still be able to ask about. Absent
    /// is never the identifier printed where a name belongs — do not fall back
    /// to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The institution he said holds that account, when he said.
    ///
    /// Beside `title` because a title alone does not always settle it: two
    /// accounts he calls `Savings`, at two banks, are one word apart in a list
    /// and are not the same question. Absent means he has not said, never that
    /// the account is held nowhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub institution: Option<String>,
    /// The amount as a decimal string, **with the sign the source printed**.
    ///
    /// Not made positive and not normalised into what the journal would post:
    /// the sign is the source's own statement about direction and the thing the
    /// owner matches against the line in front of him. For the one question
    /// whose direction is genuinely open it is evidence of nothing, which is why
    /// that question exists.
    pub amount: String,
    pub currency: CurrencyDto,
    /// The day the row states. Absent for a row that states none — which the
    /// commit will refuse for want of one, and which is published as an absence
    /// rather than filled in.
    #[serde(
        default,
        with = "iso_date::option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<String>, format = Date)]
    pub date: Option<Date>,
    /// `in` or `out`, from the source's own direction word. Absent where the
    /// source stated none, which is the condition the "which way did it go"
    /// question is asked under.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
    /// The party the source named, exactly as it printed it. Absent for the two
    /// questions asked precisely because no party was named.
    ///
    /// The string a rule would match on, so a client that groups by it groups by
    /// what a standing decision would later fire on. The row's description is
    /// deliberately not published beside it: it is the row's whole text, of
    /// unbounded length, and it belongs in no sentence read to the owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counterparty: Option<String>,
    /// The word the source filed the row under, when it printed one — the field
    /// `offered_rules` and `withheld_offers` group by, published here so that a
    /// client can see which word an open row belongs to without joining two
    /// lists by row number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_category: Option<String>,
    /// The word **you** filed the row under at the source, when the source
    /// printed one.
    ///
    /// Beside `source_category` for its reason and never instead of it: both
    /// ground a group, so an offer or a withheld entry keyed on your own word
    /// needs the same join. It is a decision you already took, and it is the one
    /// field here you will recognise at a glance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_category: Option<String>,
}

/// A set of this session's open rows put to a person as one thing.
///
/// **This is `iaam-cixz`, and the measure it is written against is the owner's
/// own.** He does not need every record: show one of the group and ask what it
/// was, because most of them share every attribute except the day, the time and
/// the amount. So a group publishes what its members agree on, how many there
/// are, how far the ones that differ run, and the one sentence to put to him.
///
/// **There is no representative row, and it was the obvious carrier.** A real
/// member is recognisable, but it is also a particular — its day and its amount
/// are true of it and of nothing else in the group — so a client that showed it
/// *as* the group would show him one line and take an answer about twenty. Every
/// member is published in full under `open_questions`, keyed by row, so a client
/// that wants a line takes one out of `rows`; and `question` is written by the
/// engine out of the shared values, so the sentence describes the group instead
/// of standing in for it.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RowGroupDto {
    /// What makes these rows one group: `one_decision`, where every member
    /// raises the same question about a row the source stated the same direction
    /// for, or `one_movement`, where the two members are the two legs of one
    /// movement the document printed twice.
    pub basis: String,
    /// The members, in row order. Never fewer than two — one row is one question
    /// already, and a group of one would be a set a client has to take apart to
    /// find that out.
    ///
    /// The count is this list's length. A `count` beside the list of the things
    /// counted would be one fact in two places.
    pub rows: Vec<u32>,
    /// What every member states alike.
    pub common: SharedRowDto,
    /// The days the members run between, over the members that state one.
    ///
    /// Absent where none of them states a day. A member that states none is
    /// still in `rows` and outside this span; its own `printed.date` says so,
    /// and a date invented for it would be the first invented value in a section
    /// whose whole point is that nothing in it is invented.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub days: Option<DaySpanDto>,
    /// The smallest and largest amount among the members, with the signs the
    /// source printed. Absent unless `common.currency` is present, because a
    /// range taken over two currencies is a pair of numbers with no unit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amounts: Option<AmountSpanDto>,
    /// The word `POST …/answer` takes in `settles` to settle the whole group in
    /// one call.
    ///
    /// `every_like_row_in_this_session` for `one_decision`, whose members are
    /// exactly the rows that reach names. `this_row` for `one_movement`, and it
    /// is not the weaker answer: the two legs are one movement, so an answer
    /// naming the other row's account settles both from either side, and a wider
    /// reach would claim rows that are not this movement.
    pub settles: String,
    /// The sentence to put to a person about the whole group, and what answering
    /// it once decides.
    ///
    /// Written by the engine and not composed by the client, which is decision
    /// 0027's finding: a surface that publishes typed values and leaves the
    /// sentence to whoever relays them gets a sentence made of field names. The
    /// members' own sentences are on the members and none of them is about the
    /// group.
    ///
    /// It never quotes `common.description`, even where that is present: a
    /// source's whole text has no place in a sentence a person is read.
    pub question: OwnerQuestionDto,
}

/// What every member of a group states alike.
///
/// Read off the members and never derived from what made them a group, so one
/// shape carries a set whose members agree about nearly everything and a set
/// whose members agree about nearly nothing. An absence is «they do not all
/// state the same thing» and never «this system could not tell»: every value
/// here is one the source printed, and each member publishes its own under
/// `open_questions[].printed`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SharedRowDto {
    /// The account every member's row is on, with the title the owner reads
    /// beside the identifier a call takes — the shape every account published
    /// for a person to read takes in this API (conventions §3.3).
    ///
    /// Absent where the members are on different accounts, which is what a
    /// `one_movement` group is, and where this instance's directory no longer
    /// holds the account they share: a group named by an identifier nobody can
    /// read is not a group anybody can be asked about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<AccountCandidateDto>,
    /// The currency every member is in. Absent where they are not all in one,
    /// which is also what makes `amounts` unpublishable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<CurrencyDto>,
    /// What every member says about which way the money went: `in`, `out`, or
    /// `unstated` where every one of them states no direction — which is a real
    /// thing to have in common and the condition the "which way did it run"
    /// question is asked under. Absent where they do not agree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
    /// The party every member named, exactly as the source printed it.
    ///
    /// Absent where they did not all name one — **including** where none of them
    /// named anybody. That is not spelt as a third value here the way `direction`
    /// spells its own: a direction is a closed vocabulary of two words and can
    /// afford a third, while this field is a name and any sentinel in it would be
    /// a name somebody could have. What the absence of a party means for the
    /// group is in `question`, and `open_questions[].printed.counterparty` says
    /// it row by row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counterparty: Option<String>,
    /// The word the source filed every member under, verbatim — the join to
    /// `offered_rules` and `withheld_offers`, which group by it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_category: Option<String>,
    /// The description every member carries, verbatim, where the source printed
    /// one and printed the same one on all of them.
    ///
    /// **The one field here that is not on `open_questions[].printed`, and the
    /// exclusion is revisited rather than reversed** (decision 0032). A
    /// description beside every one of hundreds of questions is the row's whole
    /// text, of unbounded length, published once per row; a description shared by
    /// every member of a group is one string for a set, published only where the
    /// source itself said the same thing about all of them, and a group is never
    /// a set of one.
    ///
    /// It is here because withholding it cost more than publishing it does:
    /// asked what a set of rows actually was, a client with no field that says
    /// could not answer out of this API and read the owner's raw statement
    /// instead. This is the field that answers «what were these».
    ///
    /// Absent where the source printed none and where the members' descriptions
    /// differ in any character. It never appears inside `question`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// The days a group's members run between.
///
/// Two endpoints and not a list of days, and not the earliest alone: the owner
/// is placing a group on a statement he is looking at, and «between these two»
/// tells him which page. Equal endpoints are a group that happened on one day.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DaySpanDto {
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub earliest: Date,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub latest: Date,
}

/// The amounts a group's members run between, as decimal strings with the signs
/// the source printed.
///
/// Not made positive and not totalled. For a group of rows that left an account
/// `smallest` is the **largest** sum that left, because the source printed those
/// negative — which is what publishing the source's own signs costs, and the
/// alternative costs more: a span of absolute values would agree with no line on
/// his statement.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AmountSpanDto {
    pub smallest: String,
    pub largest: String,
}

/// The identity one account's planned facts will carry into the journal.
///
/// An object rather than two identifiers flattened onto the delta or joined into
/// a string (conventions §5): the pair is a structure, and printing it as one
/// keeps the account, the source and the import together the way the commit
/// applies them.
///
/// The account is a bare identifier, on the same grounds `BatchTotalDto`'s is
/// (conventions §3.5): the assessment this sits in carries `account_resolution`,
/// which names every account these rows are on and says which of them the
/// owner's directory holds, computed by the same fold — and an origin for rows
/// on an account the directory has never heard of is exactly what this section
/// must be able to publish.
///
/// No event identifier and no row number: an origin belongs to an account's
/// whole share of the batch, and every planned fact on that account carries the
/// same one. Repeating it per row would invite a reader to believe two facts on
/// one account could differ in it.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PlannedOriginDto {
    pub account: Uuid,
    /// The source these facts will be recorded under: which channel of which
    /// account they arrive by, and what deduplication is scoped by.
    pub source: Uuid,
    /// The import a retraction would be keyed on, when this session names one.
    ///
    /// Absent where the session declared a source and no label: those rows are
    /// retracted together with every other unlabelled row of the same account
    /// and channel, which is what declaring no label means. A session that
    /// declared nothing at all always names one, derived from its own
    /// identifier — the handle the caller has held since it opened the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import: Option<Uuid>,
}

/// One fact the commit would write.
///
/// No event identifier: it is minted at commit, and naming one here would name a
/// fact that does not exist.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PlannedFactDto {
    pub row: u32,
    pub account: Uuid,
    /// The event kind, in the journal's own vocabulary.
    ///
    /// What the fact is. Why it may be written is `settled_by` beside it, and
    /// the two were one word until `iaam-rdya`.
    pub records_as: String,
    /// On whose word this row was settled: `concluded`, `directory`,
    /// `source_asserted`, `rule`, `answered` or `answered_minting_rule`.
    ///
    /// The last two are both your own answer, and they differ in what the row
    /// belongs to: under `answered_minting_rule` that answer also became a
    /// standing rule, so the row is one of the group that rule files and
    /// `settled_by_rule` names it. Under `answered` the answer generalised into
    /// nothing and the row stands alone.
    ///
    /// **`source_asserted` is the value this field was added for.** A source
    /// that asserts the far side of a row is one of the owner's accounts
    /// settles it with no question and no rule, and the fact it writes is
    /// indistinguishable in `records_as` from one his own standing rule
    /// produced. Asserting is the cheapest way for a profile to make questions
    /// disappear, and the damage it does is measured by what was **never
    /// asked** — which appears in no list of open questions. This is what a
    /// reader can catch it with.
    pub settled_by: String,
    /// The same determination in words.
    pub settled_by_explanation: String,
    /// The rule this row will be filed under, where there is one.
    ///
    /// Present for `rule` and for `answered_minting_rule` alike, because it
    /// answers «which rule is behind this row» and for both of those there is
    /// one. `settled_by` beside it is what says whether the rule filed the row
    /// or your answer to it minted the rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_by_rule: Option<String>,
    /// Signed cash this row moves on its own account, as a decimal string.
    pub amount: String,
    pub currency: CurrencyDto,
    #[serde(with = "iso_date::option", skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = Date)]
    pub date: Option<Date>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}

/// The outcome the commit records for one held row.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RowReconciliationDto {
    pub row: u32,
    /// The outcome's meaning for this row.
    pub outcome: ReconciliationOutcomeDto,
    /// The journal event kind recorded by the row, for recorded and duplicate
    /// rows. A cash transfer is exposed here as `cash_transfer`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub records_as: Option<String>,
    /// What settled a recorded or duplicate row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settled_by: Option<String>,
    /// The reason the row has no fact of its own, when one is stated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<ReconciliationReasonDto>,
    /// The human-readable explanation of `reason`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
}

impl RowReconciliationDto {
    #[must_use]
    pub fn from_domain(reconciliation: &RowReconciliation) -> Self {
        let (outcome, records_as, settled_by, reason, explanation) = match &reconciliation.outcome {
            ReconciliationOutcome::Recorded {
                records_as,
                settled_by,
            } => (
                ReconciliationOutcomeDto::Recorded,
                Some((*records_as).to_owned()),
                Some(settled_by.code().to_owned()),
                None,
                None,
            ),
            ReconciliationOutcome::Duplicate {
                records_as,
                settled_by,
            } => (
                ReconciliationOutcomeDto::Duplicate,
                Some((*records_as).to_owned()),
                Some(settled_by.code().to_owned()),
                None,
                None,
            ),
            ReconciliationOutcome::Retained { reason } => match reason {
                RetentionReason::Unreadable { .. } => (
                    ReconciliationOutcomeDto::Retained,
                    None,
                    None,
                    Some(ReconciliationReasonDto::Unreadable),
                    Some("the row could not be read into a journal fact".to_owned()),
                ),
                RetentionReason::Unanswered { .. } => (
                    ReconciliationOutcomeDto::Retained,
                    None,
                    None,
                    Some(ReconciliationReasonDto::Unanswered),
                    Some("the row is waiting for the owner's answer".to_owned()),
                ),
                RetentionReason::Quarantined { code, actual, .. } => (
                    ReconciliationOutcomeDto::Retained,
                    None,
                    None,
                    Some(ReconciliationReasonDto::Quarantined),
                    Some(format!("{code}: {actual}")),
                ),
            },
            ReconciliationOutcome::SettledWithoutFact { reason } => {
                let (reason, explanation) = match reason {
                    NoFactReason::OneAccountTwoInstruments { .. } => (
                        ReconciliationReasonDto::OneAccountTwoInstruments,
                        reason.describe(),
                    ),
                    NoFactReason::SecondLegOfOneMovement { .. } => (
                        ReconciliationReasonDto::SecondLegOfOneMovement,
                        reason.describe(),
                    ),
                };
                (
                    ReconciliationOutcomeDto::SettledWithoutFact,
                    None,
                    None,
                    Some(reason),
                    Some(explanation.to_owned()),
                )
            }
        };
        Self {
            row: reconciliation.row,
            outcome,
            records_as,
            settled_by,
            reason,
            explanation,
        }
    }
}

/// What the journal gains, and what it does not.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CommitDeltaDto {
    pub facts: Vec<PlannedFactDto>,
    /// One explicit outcome for every row held by the import session.
    pub reconciliation: Vec<RowReconciliationDto>,
    /// Rows the journal already holds under a key of theirs. They commit to
    /// `duplicate` and add nothing.
    ///
    /// Both key levels the journal itself recognises: the source's own
    /// operation identifier, scoped by the source, and the idempotency key,
    /// scoped by the owner. This list was computed from the second alone, so a
    /// row carrying a `source_operation_id` and no `idempotency_key` appeared
    /// in `facts` here and committed to `duplicate` anyway.
    pub duplicates: Vec<PlannedFactDto>,
    /// Rows the journal holds no key for, and whose shape it already holds.
    ///
    /// Never merged into `duplicates`, and the difference is what to do about
    /// them. A duplicate adds nothing and needs no reader. One of these **is**
    /// appended — it is in `facts` and in `fact_totals` as well, because that
    /// is what the commit will do — and whether it should be is a question only
    /// the owner can answer: two genuine payments of one amount on one day to
    /// one place have this exact shape, and so does the same statement imported
    /// twice by a client that sends no keys.
    ///
    /// This is §10.6's level five, which deletes nothing and proves nothing.
    /// Empty is the ordinary case. When it is not, `readiness` is
    /// `requires_owner_decision` and the commit is still allowed: a refusal
    /// here would refuse honest imports of ordinary repeated payments.
    ///
    /// **The remedy is not to resend.** A row that turns out to be a repeat is
    /// undone through `POST /v1/corrections` after the fact, or kept out of the
    /// commit by abandoning the session and feeding the rows the owner meant.
    pub resembles_recorded: Vec<ResemblingRowDto>,
    /// Rows the session keeps and the journal will not receive.
    pub retained_unrecorded: Vec<RetainedRowDto>,
    /// Rows that are settled and correctly become no fact.
    ///
    /// A third list, because it is a third outcome and not a softer kind of
    /// retention. A retained row owes something — a repair, or an answer — and
    /// these owe nothing: the row was read, understood, and the honest journal
    /// record for it is nothing at all. Reading them as retained would send a
    /// client looking for a remedy that does not exist; reading them as facts
    /// would say the journal gained something it did not.
    ///
    /// They are also the published explanation for a total that is short of the
    /// statement's own turnover with nothing wrong.
    pub settled_without_fact: Vec<SettledRowDto>,
    /// The provenance `facts` will be written under, per account.
    ///
    /// Without it a plan says what a commit will write and not what it will be
    /// written under, so a client reviewing an import before committing it
    /// cannot answer the question the review exists for: if this is wrong, what
    /// does taking it back have to name. Per account rather than once, because a
    /// session that declared nothing derives its identity from the account each
    /// row is on — one source at the top of the plan would be untrue of any
    /// session covering two accounts, and covering several is what a free
    /// session is for.
    ///
    /// Facts only. A duplicate appends nothing, so no provenance here would be
    /// the one it was written under.
    pub fact_origins: Vec<PlannedOriginDto>,
    /// What `facts` come to, per account and currency.
    ///
    /// One number to compare with one number. Without it a client checking a
    /// two-hundred-row import against the figure on the statement has to add up
    /// two hundred decimal strings, and this API's client is a language model in
    /// a system that deliberately keeps money arithmetic in the core.
    pub fact_totals: Vec<BatchTotalDto>,
    /// What `duplicates` come to, per account and currency.
    ///
    /// Separate from `fact_totals` because they answer different questions: one
    /// is what the journal gains, the other is what the source restated and the
    /// journal already holds. Their sum is neither, which is why it is not
    /// published.
    pub duplicate_totals: Vec<BatchTotalDto>,
}

/// What one account's rows in one currency come to.
///
/// `debit` and `credit` are **absolute values**, the way a statement's turnover
/// section prints them: the side carries the sign. `net` is signed, because a
/// month that spent more than it received is the ordinary case and a total
/// without a sign could not say so.
///
/// The account is a bare identifier, and this is the one place in the API where
/// that needs saying rather than assuming. The rule (conventions §3) is that a
/// published identifier of a thing the owner named carries his name for it; the
/// exemption it grants is for a response that carries its own join table,
/// computed by the same fold. This response does: `account_resolution` names
/// every account these rows are on, splitting them into the ones the owner's
/// directory holds and the ones it does not. The second list is why a name
/// cannot simply be printed here — a total over rows on an account the directory
/// has never heard of is exactly what this section must be able to publish, and
/// an invented or omitted title on those rows would be worse than the identifier
/// that is right beside them in `facts`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct BatchTotalDto {
    pub account: Uuid,
    pub currency: CurrencyDto,
    /// How many of the rows above this total folded. Rows that moved no cash on
    /// the account are not among them.
    ///
    /// `row_count` and not `rows`: those rows are not published anywhere in
    /// this response, so this is a genuine count rather than a name a caller
    /// could confuse for the list itself (§1.4b), and the plural noun is the
    /// spelling that invites exactly that confusion —
    /// [`ImportSessionContentsDto::row_count`] documents the client mistake
    /// the suffix was bought with.
    pub row_count: usize,
    /// What arrived, as a positive decimal string.
    pub debit: String,
    /// What left, as a positive decimal string.
    pub credit: String,
    /// `debit` minus `credit`, signed.
    pub net: String,
}

impl BatchTotalDto {
    #[must_use]
    pub fn from_domain(total: &BatchTotal) -> Self {
        Self {
            account: total.account.inner(),
            currency: CurrencyDto::from_domain(total.currency),
            row_count: total.rows,
            debit: minor_amount(total.debit.raw(), total.currency),
            credit: minor_amount(total.credit.raw(), total.currency),
            net: minor_amount(total.net.raw(), total.currency),
        }
    }
}

/// A row the journal can prove nothing about, which looks like a fact it holds.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ResemblingRowDto {
    pub row: u32,
    pub account: Uuid,
    /// The event kind, in the journal's own vocabulary.
    pub records_as: String,
    /// On whose word this row was settled, in `PlannedFactDto`'s vocabulary.
    pub settled_by: String,
    /// Signed cash this row moves on its own account, as a decimal string.
    pub amount: String,
    pub currency: CurrencyDto,
    #[serde(with = "iso_date::option", skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = Date)]
    pub date: Option<Date>,
    /// The key this row carries, when it carries one. Present here means the
    /// journal does **not** hold this key — otherwise the row would be in
    /// `duplicates` — so it is a repeat under a second key, if it is a repeat
    /// at all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    /// The recorded event it resembles: the earliest, where several share the
    /// shape. Read it with `GET /v1/journal` and decide.
    pub resembles: Uuid,
    /// The §10.6 hierarchy level of the match. Always `5`, the probabilistic
    /// one, and named so that a client cannot read this list as evidence.
    pub match_level: u8,
}

impl ResemblingRowDto {
    #[must_use]
    pub fn from_domain(row: &ResemblingRow) -> Self {
        let fact = PlannedFactDto::from_domain(&row.fact);
        Self {
            row: fact.row,
            account: fact.account,
            records_as: fact.records_as,
            settled_by: fact.settled_by,
            amount: fact.amount,
            currency: fact.currency,
            date: fact.date,
            idempotency_key: fact.idempotency_key,
            resembles: row.resembles.inner(),
            match_level: 5,
        }
    }
}

/// A row that is settled and correctly becomes no fact.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SettledRowDto {
    pub row: u32,
    /// The determination that settled it: `one_account_two_instruments` or
    /// `second_leg_of_one_movement`.
    ///
    /// A code and not free text: it is the same word the row's commit verdict
    /// carries in `detail`, so a client can match the two without parsing
    /// prose, and a closed list is what makes «this row needed no fact» a
    /// determination somebody can audit rather than an importer's silence.
    pub reason: String,
    /// The same determination in words, for a reader.
    pub explanation: String,
    /// The account the two payment instruments belong to.
    ///
    /// Present only for `one_account_two_instruments`, which is the reason that
    /// is about an account. It became optional when the second reason arrived:
    /// a movement recorded by another row is about a **row**, and filling this
    /// with something plausible would name an account nothing determined.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<Uuid>,
    /// The row of this session whose fact carries the movement.
    ///
    /// Present only for `second_leg_of_one_movement`, and it is what makes that
    /// determination auditable: the reader can go and look at the fact that was
    /// kept, in `commit_delta.facts`, under this row number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub records: Option<u32>,
}

/// A row that stays in the session and becomes no fact.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RetainedRowDto {
    pub row: u32,
    /// `unreadable`, `unanswered`, or `quarantined`.
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual: Option<String>,
}

/// Transfers proposed out of two one-sided movements, and the movements nothing
/// paired with.
///
/// Both halves are published. A leg that vanished from the answer because
/// nothing matched it is a leg the owner reads as an external flow by default,
/// which is the defect rather than the fix.
///
/// **`without_counterpart` is a state, not a queue.** Every cash movement
/// carrying a posting date is offered to the matcher, because nothing printed in
/// a row says whether it is half of a transfer: a payment in a shop and the
/// outgoing leg of a transfer between two of the owner's banks are the same row
/// until a counterpart turns up on another account. So a movement no counterpart
/// was proposed for is listed there, and for everything that is not a transfer —
/// a card payment, a salary, a cash withdrawal — that is its correct and
/// permanent state. There is nothing for the owner to do about it.
///
/// The ordinary shape of an import containing no transfers is therefore
/// `candidates: []` beside a `without_counterpart` holding every row of it: five
/// deposits and withdrawals produce five legs with no counterpart and nothing to
/// confirm. What deserves attention is `candidates`, which are the pairs put to
/// the owner to judge, and, inside an import session, the readiness that counts
/// them.
///
/// The field was called `unmatched`, and the paragraph above used to be twice
/// this length because the name was working against it: under a parent called
/// `cross_source_matching`, `unmatched` reads as *failed to match* or *still
/// being worked on*, and an external agent read it exactly that way in spite of
/// the documentation. [`TransferLegDto`] below records the opposite decision —
/// an imprecise wire name kept rather than broken — and the two are consistent:
/// a type name that overstates what a row is costs a reader a second, while a
/// field name that reads as pending work cost a false alarm on every import the
/// owner made, for as long as the name stood.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CrossSourceMatchingDto {
    /// Pairs proposed for the owner to confirm. Empty is the ordinary case: most
    /// sources contain no transfer between two of the owner's own accounts.
    pub candidates: Vec<PairingCandidateDto>,
    /// Cash movements for which no counterpart was proposed — permanently, for
    /// every movement that is not half of a transfer.
    ///
    /// A long list here beside an empty `candidates` says only that the source
    /// held no transfer, which is what most sources hold.
    pub without_counterpart: Vec<TransferLegDto>,
}

/// One side of a cash movement, which may or may not be half of a transfer.
///
/// Rendered from any recorded or planned `CashOut` or `CashIn` that carries a
/// posting date, so appearing here — in `without_counterpart` above all —
/// asserts nothing about the row beyond its having moved cash on a day.
///
/// The domain type behind it is called `CashLeg` for exactly that reason: naming
/// it after transfers claimed of every row the thing the owner alone decides.
/// The two names differ on purpose, and this one keeps `Transfer` because it is
/// published in the OpenAPI schema and clients hold it; renaming the wire would
/// break them for a word. That the field beside it *was* renamed is not a
/// reversal: what is bought here is a more accurate noun, and what was bought
/// there was the end of a recurring false alarm.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TransferLegDto {
    /// The journal event, when the leg is already recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event: Option<Uuid>,
    /// The session and row, when the leg is still an observation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row: Option<u32>,
    pub account: Uuid,
    /// `in` or `out`.
    pub direction: String,
    pub amount: String,
    pub currency: CurrencyDto,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub date: Date,
    /// What the source printed beside the row. Evidence, never matched on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub import: Option<Uuid>,
}

/// Two legs proposed as one movement, and what the proposal rests on.
///
/// A proposal and nothing more: appearing here relates the two legs in no way
/// the journal knows about, and both go on counting separately until the owner
/// confirms the pairing.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PairingCandidateDto {
    pub outgoing: TransferLegDto,
    pub incoming: TransferLegDto,
    pub evidence: PairingEvidenceDto,
}

/// What the two legs agree on.
///
/// The fields, not a score: a confidence number would be an opinion the owner
/// cannot check, and these are checkable.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PairingEvidenceDto {
    pub amount: String,
    pub currency: CurrencyDto,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub outgoing_date: Date,
    #[serde(with = "iso_date")]
    #[schema(value_type = String, format = Date)]
    pub incoming_date: Date,
    pub days_apart: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outgoing_reference: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incoming_reference: Option<String>,
    /// Whether each leg has exactly this one counterpart. `false` means the
    /// candidates cannot all be true.
    pub sole_candidate: bool,
}

/// The owner relating two recorded legs.
///
/// `acknowledge_retraction` is required for the same reason every correction
/// requires it: confirming stops both one-sided movements counting, in reports
/// the owner has already read.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ConfirmTransferPairingRequest {
    pub outgoing: Uuid,
    pub incoming: Uuid,
    #[serde(default)]
    pub acknowledge_retraction: bool,
}

/// What confirming one pairing wrote.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ConfirmedPairingDto {
    pub outgoing: Uuid,
    pub incoming: Uuid,
    /// The transfer that supersedes the outgoing leg. Absent when the journal
    /// already held it, which is what confirming one pairing twice looks like.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transfer: Option<Uuid>,
}

impl ImportPlanDto {
    #[must_use]
    pub fn from_domain(plan: &ImportPlan) -> Self {
        let (readiness_detail, readiness) = match &plan.readiness {
            Readiness::Ready => (None, plan.readiness.code()),
            Readiness::Blocked { reason } => (Some(reason.clone()), plan.readiness.code()),
            Readiness::RequiresOwnerDecision {
                unanswered_questions,
                transfer_candidates,
                rows_resembling_recorded,
            } => (
                Some(format!(
                    "{unanswered_questions} question(s) unanswered, \
                     {transfer_candidates} transfer candidate(s) unconfirmed, \
                     {rows_resembling_recorded} row(s) resembling facts the journal \
                     already holds; see commit_delta.resembles_recorded"
                )),
                plan.readiness.code(),
            ),
            Readiness::DoesNotReconcile {
                mismatched_figures,
                misplaced_rows,
            } => (
                Some(format!(
                    "{mismatched_figures} control figure(s) the source printed do not \
                     agree with the rows, and {misplaced_rows} row(s) fall outside the \
                     interval it states; see control_reconciliation"
                )),
                plan.readiness.code(),
            ),
        };
        Self {
            session: ImportSessionDto::from_domain(&plan.session),
            revision: plan.revision.0.clone(),
            source_inventory: SourceInventoryDto {
                source: plan.source_inventory.source.map(|id| id.inner()),
                import: plan.source_inventory.import.map(|id| id.inner()),
                documents: plan.source_inventory.documents.clone(),
                row_count: plan.source_inventory.rows,
                period_from: plan.source_inventory.period.map(|(from, _)| from),
                period_to: plan.source_inventory.period.map(|(_, to)| to),
                accounts: plan
                    .source_inventory
                    .accounts
                    .iter()
                    .map(|id| id.inner())
                    .collect(),
            },
            account_resolution: AccountResolutionDto {
                resolved: plan
                    .account_resolution
                    .resolved
                    .iter()
                    .map(|id| id.inner())
                    .collect(),
                missing: plan
                    .account_resolution
                    .missing
                    .iter()
                    .map(|id| id.inner())
                    .collect(),
                conflicting: plan.account_resolution.conflicting.clone(),
                unrecognised: plan.account_resolution.unrecognised.clone(),
            },
            scope_assessment: ScopeAssessmentDto {
                in_contour: plan
                    .scope_assessment
                    .in_contour
                    .iter()
                    .map(|id| id.inner())
                    .collect(),
                explicitly_outside: plan
                    .scope_assessment
                    .explicitly_outside
                    .iter()
                    .map(|id| id.inner())
                    .collect(),
                awaiting_disposition: plan
                    .scope_assessment
                    .awaiting_disposition
                    .iter()
                    .map(|id| id.inner())
                    .collect(),
            },
            interpretation: InterpretationDto {
                resolved: plan
                    .interpretation
                    .resolved
                    .iter()
                    .map(PlannedFactDto::from_domain)
                    .collect(),
                open_questions: plan
                    .interpretation
                    .open_questions
                    .iter()
                    .map(|open| OpenQuestionDto {
                        row: open.row,
                        question: open.question.inner(),
                        prompt: open.prompt.clone(),
                        printed: open.printed.as_ref().map(PrintedRowDto::from_domain),
                        alternatives: open
                            .alternatives
                            .iter()
                            .copied()
                            .map(AnswerAlternativeDto::from_domain)
                            .collect(),
                        alike: open.alike.clone(),
                        pair: open.pair.map(|pair| MirroredPairDto {
                            id: pair.id,
                            row: pair.row,
                        }),
                    })
                    .collect(),
                offered_rules: plan
                    .interpretation
                    .offered_rules
                    .iter()
                    .map(|offered| OfferedRuleDto {
                        matcher: RuleMatcherDto::from_domain(&offered.matcher),
                        question: OwnerQuestionDto::from_domain(&offered.question),
                        covers: offered.covers.clone(),
                        contains: RowShapeDto::from_domain(&offered.contains),
                    })
                    .collect(),
                withheld_offers: plan
                    .interpretation
                    .withheld_offers
                    .iter()
                    .map(|withheld| WithheldOfferDto {
                        filed_by: withheld.filed_by.code().to_owned(),
                        filed_under: withheld.filed_under.clone(),
                        covers: withheld.covers.clone(),
                        contains: withheld
                            .contains
                            .iter()
                            .map(RowShapeDto::from_domain)
                            .collect(),
                        reason: withheld.reason.clone(),
                    })
                    .collect(),
                answer_accounts: plan
                    .interpretation
                    .answer_accounts
                    .iter()
                    .map(|candidate| AccountCandidateDto {
                        id: candidate.id.inner(),
                        title: candidate.title.clone(),
                        institution: candidate.institution.clone(),
                    })
                    .collect(),
                groups: plan
                    .interpretation
                    .groups
                    .iter()
                    .map(RowGroupDto::from_domain)
                    .collect(),
            },
            cross_source_matching: CrossSourceMatchingDto::from_domain(&plan.cross_source_matching),
            commit_delta: CommitDeltaDto {
                facts: plan
                    .commit_delta
                    .facts
                    .iter()
                    .map(PlannedFactDto::from_domain)
                    .collect(),
                reconciliation: plan
                    .commit_delta
                    .reconciliation
                    .iter()
                    .map(RowReconciliationDto::from_domain)
                    .collect(),
                duplicates: plan
                    .commit_delta
                    .duplicates
                    .iter()
                    .map(PlannedFactDto::from_domain)
                    .collect(),
                resembles_recorded: plan
                    .commit_delta
                    .resembles_recorded
                    .iter()
                    .map(ResemblingRowDto::from_domain)
                    .collect(),
                retained_unrecorded: plan
                    .commit_delta
                    .retained_unrecorded
                    .iter()
                    .map(RetainedRowDto::from_domain)
                    .collect(),
                settled_without_fact: plan
                    .commit_delta
                    .settled_without_fact
                    .iter()
                    .map(SettledRowDto::from_domain)
                    .collect(),
                fact_origins: plan
                    .commit_delta
                    .fact_origins
                    .iter()
                    .map(PlannedOriginDto::from_domain)
                    .collect(),
                fact_totals: plan
                    .commit_delta
                    .fact_totals
                    .iter()
                    .map(BatchTotalDto::from_domain)
                    .collect(),
                duplicate_totals: plan
                    .commit_delta
                    .duplicate_totals
                    .iter()
                    .map(BatchTotalDto::from_domain)
                    .collect(),
            },
            control_reconciliation: ControlReconciliationDto::from_domain(
                &plan.control_reconciliation,
            ),
            readiness: readiness.to_owned(),
            readiness_detail,
        }
    }
}

impl PlannedOriginDto {
    #[must_use]
    pub fn from_domain(origin: &PlannedOrigin) -> Self {
        Self {
            account: origin.account.inner(),
            source: origin.source.inner(),
            import: origin.import.map(|import| import.inner()),
        }
    }
}

impl PlannedFactDto {
    #[must_use]
    pub fn from_domain(fact: &PlannedFact) -> Self {
        Self {
            row: fact.row,
            account: fact.account.inner(),
            records_as: fact.records_as.to_owned(),
            settled_by: fact.settled_by.code().to_owned(),
            settled_by_explanation: fact.settled_by.describe().to_owned(),
            settled_by_rule: match &fact.settled_by {
                FactBasis::Rule { rule, .. } | FactBasis::AnsweredMintingRule { rule, .. } => {
                    Some(rule.inner().to_string())
                }
                FactBasis::Concluded
                | FactBasis::Directory
                | FactBasis::SourceAsserted
                | FactBasis::Answered => None,
            },
            amount: minor_amount(fact.amount_minor, fact.currency),
            currency: CurrencyDto::from_domain(fact.currency),
            date: fact.date,
            idempotency_key: fact.idempotency_key.clone(),
        }
    }
}

impl PrintedRowDto {
    #[must_use]
    pub fn from_domain(printed: &PrintedRow) -> Self {
        Self {
            account: printed.account.inner(),
            // Copied, never looked up. The pair is built where the plan is
            // built, out of the directory every row of it was resolved against
            // (§3.4): a name joined here would be a second reading of the store
            // and could name one account two ways in one response.
            title: printed.title.clone(),
            institution: printed.institution.clone(),
            // `minor_amount`, as every other amount this API publishes: a JSON
            // number would stop being the fact it states. The sign it carries is
            // the source's, unaltered.
            amount: minor_amount(printed.amount_minor, printed.currency),
            currency: CurrencyDto::from_domain(printed.currency),
            date: printed.date,
            direction: printed.movement.map(movement_code),
            counterparty: printed.counterparty.clone(),
            source_category: printed.source_category.clone(),
            owner_category: printed.owner_category.clone(),
        }
    }
}

impl RowShapeDto {
    #[must_use]
    pub fn from_domain(shape: &RowShape) -> Self {
        Self {
            direction: shape.movement.map(movement_code),
            counterparty_named: shape.counterparty_named,
            rows: shape.rows.clone(),
        }
    }
}

/// The wire word for a direction the source stated.
///
/// One function, so the sections that publish a direction out of an open
/// question — the row it is about, the shape its group has, and what the members
/// of a group agree on — cannot come to spell it differently from each other or
/// from `TransferLegDto.direction`. A group's third word, `unstated`, is written
/// where that group is built and not here: «they all stated none» is a fact about
/// a set of rows and not a direction, and putting it in this function would give
/// a `Movement` three values.
fn movement_code(movement: Movement) -> String {
    match movement {
        Movement::In => "in",
        Movement::Out => "out",
    }
    .to_owned()
}

impl RowGroupDto {
    /// One set of open rows as a person is put the question about it.
    #[must_use]
    pub fn from_domain(group: &RowGroup) -> Self {
        Self {
            basis: group.basis.code().to_owned(),
            rows: group.rows.clone(),
            common: SharedRowDto::from_domain(&group.common),
            days: group.days.map(|days| DaySpanDto {
                earliest: days.earliest,
                latest: days.latest,
            }),
            // The invariant `AmountSpanDto` states, enforced by the shape of the
            // conversion rather than by a check beside it: no currency, no span.
            // The engine publishes neither without the other, and a `zip` that
            // dropped one silently is the whole reason it is written this way.
            amounts: group
                .amounts
                .zip(group.common.currency)
                .map(|(amounts, currency)| AmountSpanDto {
                    smallest: minor_amount(amounts.smallest_minor, currency),
                    largest: minor_amount(amounts.largest_minor, currency),
                }),
            settles: group.settles.code().to_owned(),
            question: OwnerQuestionDto::from_domain(&group.question),
        }
    }
}

impl SharedRowDto {
    /// What the members of one group state alike.
    ///
    /// The direction goes through `movement_code` like every other direction
    /// this response publishes, and the third word is written here rather than
    /// in the engine: «they all stated none» is a fact about a group and not a
    /// direction, so putting it inside that function would give a `Movement`
    /// three values.
    #[must_use]
    pub fn from_domain(common: &SharedRow) -> Self {
        Self {
            account: common.account.as_ref().map(|held| AccountCandidateDto {
                id: held.id.inner(),
                title: held.title.clone(),
                institution: held.institution.clone(),
            }),
            currency: common.currency.map(CurrencyDto::from_domain),
            direction: common.movement.map(|movement| match movement {
                SharedMovement::Stated(stated) => movement_code(stated),
                SharedMovement::NoneStated => "unstated".to_owned(),
            }),
            counterparty: common.counterparty.clone(),
            source_category: common.source_category.clone(),
            description: common.description.clone(),
        }
    }
}

impl SettledRowDto {
    #[must_use]
    pub fn from_domain(settled: &SettledRow) -> Self {
        let (account, records) = match settled.reason {
            NoFactReason::OneAccountTwoInstruments { account } => (Some(account.inner()), None),
            NoFactReason::SecondLegOfOneMovement { records } => (None, Some(records)),
        };
        Self {
            row: settled.row,
            reason: settled.reason.code().to_owned(),
            explanation: settled.reason.describe().to_owned(),
            account,
            records,
        }
    }
}

impl RetainedRowDto {
    #[must_use]
    pub fn from_domain(retained: &RetainedRow) -> Self {
        match &retained.reason {
            RetentionReason::Unreadable {
                field,
                expected,
                actual,
            } => Self {
                row: retained.row,
                reason: "unreadable".to_owned(),
                code: None,
                question: None,
                field: Some(field.clone()),
                expected: Some(expected.clone()),
                actual: Some(actual.clone()),
            },
            RetentionReason::Unanswered { question } => Self {
                row: retained.row,
                reason: "unanswered".to_owned(),
                code: None,
                question: Some(question.inner()),
                field: None,
                expected: None,
                actual: None,
            },
            RetentionReason::Quarantined {
                field,
                code,
                actual,
            } => Self {
                row: retained.row,
                reason: "quarantined".to_owned(),
                code: Some((*code).to_owned()),
                question: None,
                field: Some(field.clone()),
                expected: None,
                actual: Some(actual.clone()),
            },
        }
    }
}

impl CrossSourceMatchingDto {
    #[must_use]
    pub fn from_domain(proposals: &Proposals) -> Self {
        Self {
            candidates: proposals
                .candidates
                .iter()
                .map(|candidate| PairingCandidateDto {
                    outgoing: TransferLegDto::from_domain(&candidate.outgoing),
                    incoming: TransferLegDto::from_domain(&candidate.incoming),
                    evidence: PairingEvidenceDto {
                        amount: minor_amount(
                            candidate.evidence.amount_minor,
                            candidate.evidence.currency,
                        ),
                        currency: CurrencyDto::from_domain(candidate.evidence.currency),
                        outgoing_date: candidate.evidence.outgoing_date,
                        incoming_date: candidate.evidence.incoming_date,
                        days_apart: candidate.evidence.days_apart,
                        outgoing_reference: candidate.evidence.outgoing_reference.clone(),
                        incoming_reference: candidate.evidence.incoming_reference.clone(),
                        sole_candidate: candidate.evidence.sole_candidate,
                    },
                })
                .collect(),
            without_counterpart: proposals
                .unmatched
                .iter()
                .map(TransferLegDto::from_domain)
                .collect(),
        }
    }
}

impl TransferLegDto {
    #[must_use]
    pub fn from_domain(leg: &CashLeg) -> Self {
        let (event, session, row) = match leg.origin {
            LegOrigin::Recorded { event } => (Some(event.inner()), None, None),
            LegOrigin::Observed { session, row } => (None, Some(session.inner()), Some(row)),
        };
        Self {
            event,
            session,
            row,
            account: leg.account.inner(),
            direction: movement_code(leg.direction),
            amount: minor_amount(leg.amount_minor, leg.currency),
            currency: CurrencyDto::from_domain(leg.currency),
            date: leg.date,
            reference: leg.reference.clone(),
            import: leg.import.map(|id| id.inner()),
        }
    }
}

impl ConfirmedPairingDto {
    #[must_use]
    pub fn from_domain(confirmed: &ConfirmedPairing) -> Self {
        Self {
            outgoing: confirmed.outgoing.inner(),
            incoming: confirmed.incoming.inner(),
            transfer: confirmed.transfer.map(|id| id.inner()),
        }
    }
}

/// An amount in minor units as the decimal string this API publishes.
///
/// The same rendering every other amount uses: a JSON number would stop being
/// the fact it states, because `0.1` is not one tenth in binary floating point.
fn minor_amount(minor: i64, currency: CurrencyCode) -> String {
    Money::new(PostedMinor::new(minor), currency)
        .to_calc_dec()
        .inner()
        .to_string()
}

// ---------------------------------------------------------------------------
// Source profiles: the format catalogue, and a document read through one
// (decision 0019)
// ---------------------------------------------------------------------------

/// One source profile this instance reads documents with.
///
/// The digest travels beside the id and the version because a version is a name
/// for a **content**: without it, "which rows did version 3 read" is not a
/// question with a set for an answer, and the facts a wrong profile wrote are
/// not a group anything could retract.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SourceProfileDto {
    /// The profile's name within this instance, and the middle segment of the
    /// `profile/<id>/<version>` every fact it produced records as its reader.
    pub id: String,
    pub version: u32,
    /// SHA-256 of the profile file, in hexadecimal.
    pub digest: String,
    /// The institution that prints this document.
    pub issuer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_label: Option<String>,
    /// `bundled` for a profile this build ships, `local` for one the operator
    /// supplied.
    pub origin: String,
    /// The file it was read from, for a human reading a catalogue.
    pub file: String,
    /// The header cells a document must all carry for this profile to
    /// recognise it. Published because it is what an operator compares against
    /// his own export when a document is refused as unrecognised.
    pub recognised_by: Vec<String>,
}

/// One file this instance refused, and why.
///
/// Published rather than logged, and that is the point of it: a profile that is
/// merely absent looks exactly like one that was never written, and the
/// operator who mounted a directory of his own is the one person who can see
/// the difference and fix it.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RefusedProfileDto {
    /// The id the file claimed, where it got far enough to claim one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub origin: String,
    pub file: String,
    /// What was wrong, naming the place in the file, what was admissible there,
    /// and what was written.
    pub reason: String,
}

/// The format catalogue of this deployment.
///
/// An object rather than a bare array because the answer carries two lists and
/// neither is a property of the other: `profiles` — what this instance reads —
/// and `refused` — what it refused to read, and why. A caller that saw only
/// the first could not tell a profile nobody wrote from one that failed to
/// load.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SourceProfileCatalogueDto {
    /// One entry per document format this instance can read.
    pub profiles: Vec<SourceProfileDto>,
    /// One entry per file this instance would not read, and why.
    pub refused: Vec<RefusedProfileDto>,
}

/// Which profile read a document, on the response that says so.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ReadingProfileDto {
    pub id: String,
    pub version: u32,
    pub digest: String,
    pub issuer: String,
    pub origin: String,
    /// The reader every fact out of this document will record:
    /// `profile/<id>/<version>`.
    pub parser_version: String,
}

/// One record of the document, and what became of it.
///
/// The field names are [`ImportRowDto`]'s, deliberately, so that a client which
/// already reads the outcome of a fed row reads this one too. Two things are
/// different and both are the document's own: `locator` is the record's
/// position in the **file**, which is what an operator counts to when a refusal
/// names a line, and `row` is absent for a record the reader could not read at
/// all — such a record never became a row of the session, and reporting a
/// session position for it would name something that does not exist.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SourceDocumentRowDto {
    /// The record's one-based position in the document, header row included —
    /// the number an operator counts to in his own file.
    ///
    /// Counted in newline bytes up to the byte the record begins at, so a
    /// newline **inside a quoted field** does not shift it: the line this names
    /// is the line the record starts on, and a record spanning three lines is
    /// named by the first.
    ///
    /// This is the number that addresses the owner's file, and `row` below is
    /// not (`iaam-f6y4`). Where a caller must show him the raw lines behind a
    /// set of questions, this is the field to keep.
    pub locator: u64,
    /// The row's position in the session, where the session holds it.
    ///
    /// **It is not `locator` and it is not the document's line.** It is the
    /// position this record took among what the session was handed, in
    /// submission order, assigned by the session as one more than the highest it
    /// had issued. Two numbers, two counters: a record the reader **refused**
    /// occupies a line of the document and takes no row of the session, so from
    /// the first refusal onwards the two differ by the number of refusals above,
    /// and nothing is reordered to make them differ. A caller that matched
    /// question rows against the lines of the owner's file therefore saw the
    /// first few agree and the rest drift, and concluded — twice, wrongly —
    /// that the reading had reordered the document.
    ///
    /// **This object is the bridge, and it is the only one published.** Every
    /// row the session took is named here by both numbers at once, so keep this
    /// response if the owner's own lines will be wanted: a question carries
    /// `row`, and no read turns a `row` back into a `locator`. A caller that did
    /// not keep it need not hold the file either — reading a kept document into
    /// the same session again returns the rows it already took, with their
    /// locators, and writes nothing, because a row is idempotent under its own
    /// key.
    ///
    /// Absent for a record the reader could not read at all: such a record never
    /// became a row of the session, and reporting a session position for it
    /// would name something that does not exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row: Option<u32>,
    /// `held`, `needs_classification`, `settled`, `rejected`, or `unreadable`
    /// for a record the reader could not read into a row.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alternatives: Option<Vec<AnswerAlternativeDto>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual: Option<String>,
}

impl SourceDocumentRowDto {
    #[must_use]
    fn from_domain(row: &DocumentRow) -> Self {
        let base = Self {
            locator: row.locator(),
            row: None,
            state: String::new(),
            reason: None,
            explanation: None,
            question_id: None,
            prompt: None,
            alternatives: None,
            field: None,
            expected: None,
            actual: None,
        };
        match row {
            DocumentRow::Unreadable { rejection, .. } => Self {
                state: "unreadable".to_owned(),
                field: Some(rejection.field.clone()),
                expected: Some(rejection.expected.clone()),
                actual: Some(rejection.actual.clone()),
                ..base
            },
            DocumentRow::Held { held, .. } => {
                let held = ImportRowDto::from_domain(held);
                Self {
                    row: Some(held.row),
                    state: held.state,
                    reason: held.reason,
                    explanation: held.explanation,
                    question_id: held.question_id,
                    prompt: held.prompt,
                    alternatives: held.alternatives,
                    field: held.field,
                    expected: held.expected,
                    actual: held.actual,
                    ..base
                }
            }
        }
    }
}

/// What one document became.
///
/// An object with `rows` beside it, as `POST /v1/documents` answers: the
/// document's own identity, the profile that read it and the version that
/// identity will be recorded under are facts about the answer as a whole, and
/// no row can carry them.
///
/// **Nothing here is in the journal.** The rows are held by the session named
/// on this response, they will be written at commit and at no other moment, and
/// the questions among them are what a cash statement raises and a broker
/// report does not.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SourceDocumentDto {
    pub session: Uuid,
    /// The identifier the kept document is on record under, so it can be read
    /// again under a later profile version without anybody holding the file a
    /// second time.
    pub source: Uuid,
    /// SHA-256 of the document, in hexadecimal. Half of every derived row key,
    /// so the same file read twice writes nothing the second time.
    pub document_hash: String,
    pub profile: ReadingProfileDto,
    pub rows: Vec<SourceDocumentRowDto>,
    /// The accounts this document asked for that this instance could not place.
    ///
    /// «Could not place» is the exact claim, and it covers two states the row
    /// refusals tell apart: the string names none of the owner's accounts, which
    /// is the ordinary one, or it names more than one and the reading refused
    /// rather than choosing. Neither is a conclusion about what the account is.
    ///
    /// One entry per distinct name, in the order the document first printed it,
    /// with the number of the document's records that printed it. **A summary of
    /// the refusals below and never an addition to them**: every one of those
    /// records is refused by name and locator in `rows`, which stays the
    /// contract; this says the same thing once per account instead of once per
    /// record, so that a statement whose two hundred rows are on seven unknown
    /// accounts is answered in seven lines.
    ///
    /// Nothing here is a conclusion. The count is arithmetic over this reading —
    /// how many records printed the string — and not a count of movements, since
    /// those records were refused and nothing was read out of them. No account
    /// is proposed, none is created, and the string is not interpreted: it is the
    /// cell as the document printed it, which is the only thing anybody here
    /// knows about that account.
    ///
    /// Empty for a document that names its account in no column: such a profile
    /// takes the caller's declaration, which is resolved once for the whole
    /// document rather than once per record.
    pub unresolved_accounts: Vec<UnresolvedAccountDto>,
}

/// One account a document asked for by a name this instance could not place.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UnresolvedAccountDto {
    /// The cell as the document printed it, trimmed and otherwise verbatim.
    pub printed: String,
    /// Records of this document that printed it. Named `records` and not `rows`
    /// because `rows` beside it is the list of outcomes, and one word for a
    /// count and a list is how a reader comes to believe the count indexes the
    /// list (conventions §3.5).
    pub records: usize,
}

impl SourceDocumentDto {
    #[must_use]
    pub fn from_domain(import: &DocumentImport) -> Self {
        Self {
            session: import.session.inner(),
            source: import.source.inner(),
            document_hash: import.document_hash.clone(),
            profile: ReadingProfileDto {
                id: import.profile.id.clone(),
                version: import.profile.version,
                digest: import.profile.digest.clone(),
                issuer: import.profile.issuer.clone(),
                origin: import.profile.origin.clone(),
                parser_version: format!(
                    "profile/{id}/{version}",
                    id = import.profile.id,
                    version = import.profile.version
                ),
            },
            rows: import
                .rows
                .iter()
                .map(SourceDocumentRowDto::from_domain)
                .collect(),
            unresolved_accounts: import
                .unresolved_accounts
                .iter()
                .map(|name| UnresolvedAccountDto {
                    printed: name.printed.clone(),
                    records: name.records,
                })
                .collect(),
        }
    }
}

/// Reading a document into a session. The route body is the document's bytes.
#[derive(Debug, Clone, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct SourceDocumentParams {
    /// The profile to read with. Omitted, the instance asks which of its
    /// profiles recognises the document, and refuses one that two recognise
    /// rather than choosing between them.
    #[serde(default)]
    pub profile: Option<String>,
    /// The account this document is a statement of, for a profile whose
    /// document does not print one. Omitted, the session's own declared account
    /// stands in.
    #[serde(default)]
    pub account: Option<Uuid>,
    /// The SHA-256 of a document this instance already kept, to read again
    /// **instead of** sending the bytes. Required when the body is empty, and
    /// refused beside a body: two documents in one request name two different
    /// readings and only one of them could happen.
    ///
    /// This is how a corrected profile reaches rows already imported: retract
    /// the import, then read the stored document again. The owner does not have
    /// to still hold the file, and the agent never holds it at all.
    #[serde(default)]
    pub document: Option<String>,
}

impl crate::extract::QueryRequirements for DocumentParams {
    const REQUIRED: &'static [&'static str] = &[];
}

impl crate::extract::QueryRequirements for ReconciliationParams {
    const REQUIRED: &'static [&'static str] = &["account", "from", "to"];
}

impl crate::extract::QueryRequirements for SourceDocumentParams {
    const REQUIRED: &'static [&'static str] = &[];
}

/// The catalogue, as the transport publishes it.
#[must_use]
pub fn source_profile_catalogue_dto(catalogue: &ProfileCatalogue) -> SourceProfileCatalogueDto {
    SourceProfileCatalogueDto {
        profiles: catalogue
            .installed()
            .iter()
            .map(|installed| SourceProfileDto {
                id: installed.profile.id().to_owned(),
                version: installed.profile.version(),
                digest: installed.profile.digest().to_owned(),
                issuer: installed.profile.issuer().to_owned(),
                document_label: installed.profile.document_label().map(ToOwned::to_owned),
                origin: installed.origin.code().to_owned(),
                file: installed.origin.file(),
                recognised_by: installed.profile.recognised_by().to_vec(),
            })
            .collect(),
        refused: catalogue
            .refused()
            .iter()
            .map(|refused| RefusedProfileDto {
                id: refused.id.clone(),
                origin: refused.origin.code().to_owned(),
                file: refused.origin.file(),
                reason: refused.reason.clone(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod question_publishers {
    //! Every surface that publishes a question publishes the answers it admits
    //! (`iaam-ulib`, decision 0029).
    //!
    //! Five shapes now say «here is a question»: the ingest verdict, the held
    //! row, the document row, the question route, and the session's assessment.
    //! Four of them carried the words that answer it and the fifth carried the
    //! sentence alone, so an agent reading the assessment to work a session went
    //! hunting across routes — including one that does not exist — for a list
    //! every other publisher already had.
    //!
    //! What these hold is that the five agree, word for word and consequence for
    //! consequence. They cannot hold that a sixth publisher will: a guard over
    //! the set of publishers would have to enumerate them, and an enumeration is
    //! the thing that goes stale. What makes a sixth one right is that it reads
    //! `stored_alternatives` or `AnswerShape::consequence`, which is where the
    //! argument is written.

    use super::*;
    use iaam_app::ingest::classification::Question;
    use iaam_app::ports::ImportQuestionView;
    use iaam_core::ids::{ClassificationRuleId, ImportQuestionId, ImportSessionId};

    fn codes(alternatives: &[AnswerAlternativeDto]) -> Vec<String> {
        alternatives
            .iter()
            .map(|alternative| alternative.answer.clone())
            .collect()
    }

    /// One question, published by every shape, says the same thing.
    #[test]
    fn the_shapes_that_publish_a_question_publish_one_vocabulary() {
        let asked = Question::IsInflowIncome {
            account: AccountId(Uuid::new_v4()),
        };
        let shapes = asked.alternatives();
        let published: Vec<AnswerAlternativeDto> = shapes
            .iter()
            .copied()
            .map(AnswerAlternativeDto::from_domain)
            .collect();
        let expected = codes(&published);
        assert_eq!(
            expected,
            vec!["income", "received", "refund"],
            "the question's own list, and the one every publisher renders"
        );
        for alternative in &published {
            assert!(
                !alternative.consequence.is_empty(),
                "an alternative that decides nothing is not one of the seven: {}",
                alternative.answer
            );
        }
    }

    /// Every word the vocabulary has says what it does to his report.
    ///
    /// The non-vacuity: the assertion above is made of one question's three
    /// words, and a word added to the vocabulary and left mute would not be in
    /// it. This walks the whole set instead, so the omission fails here.
    #[test]
    fn every_word_that_may_be_said_says_what_it_decides() {
        for shape in [
            AnswerShape::SentToOwnAccount,
            AnswerShape::ReceivedFromOwnAccount,
            AnswerShape::Paid,
            AnswerShape::Received,
            AnswerShape::Fee,
            AnswerShape::Income,
            AnswerShape::Refund,
        ] {
            let published = AnswerAlternativeDto::from_domain(shape);
            assert_eq!(published.answer, shape.code());
            assert_eq!(published.needs_account, shape.needs_account());
            assert_eq!(published.consequence, shape.consequence());
            assert!(
                published.consequence.len() > 40,
                "«{}» is published with a consequence that says nothing",
                shape.code()
            );
        }
    }

    /// A question read back carries no claim about which call settled it.
    ///
    /// `also_settled` is a property of the answering call and of nothing else:
    /// the session stores which rows are answered, never which answer reached
    /// them, so a listing that filled this in would be inventing a fact.
    #[test]
    fn a_question_merely_read_says_nothing_about_what_settled_it() {
        let asked = AnswerableQuestion {
            view: ImportQuestionView {
                id: ImportQuestionId(Uuid::new_v4()),
                session: ImportSessionId(Uuid::new_v4()),
                row: 1,
                question: serde_json::to_string(&Question::IsOutflowAFee {
                    account: AccountId(Uuid::new_v4()),
                })
                .expect("a question"),
                alternatives: "[\"fee\",\"paid\"]".to_owned(),
                prompt: "Was it a fee, or a payment out?".to_owned(),
                asked_at: "2026-03-01T00:00:00Z".to_owned(),
                answered_at: None,
                answer: None,
                rule: None,
            },
            accounts: Vec::new(),
            generalisation: Generalisation::Unanswered,
            settled_without_answer: None,
        };
        let published = ImportQuestionDto::from_domain(&asked);
        assert!(published.also_settled.is_empty());
        assert_eq!(codes(&published.alternatives), vec!["fee", "paid"]);
    }

    /// A question a standing rule settled says so, in the words the assessment
    /// uses about the same row.
    ///
    /// `answered_at` is absent and always will be — he never answered it — so
    /// this field is the only thing between a caller and putting a decision to
    /// him that his own earlier decision already made (`iaam-m2oi`).
    #[test]
    fn a_question_a_rule_settled_publishes_what_settled_it_and_not_an_answer() {
        let asked = AnswerableQuestion {
            view: ImportQuestionView {
                id: ImportQuestionId(Uuid::new_v4()),
                session: ImportSessionId(Uuid::new_v4()),
                row: 1,
                question: serde_json::to_string(&Question::IsOutflowAFee {
                    account: AccountId(Uuid::new_v4()),
                })
                .expect("a question"),
                alternatives: "[\"fee\",\"paid\"]".to_owned(),
                prompt: "Was it a fee, or a payment out?".to_owned(),
                asked_at: "2026-03-01T00:00:00Z".to_owned(),
                answered_at: None,
                answer: None,
                rule: None,
            },
            accounts: Vec::new(),
            generalisation: Generalisation::Unanswered,
            settled_without_answer: Some(QuestionSettlement::Fact {
                basis: FactBasis::Rule {
                    rule: ClassificationRuleId(Uuid::new_v4()),
                    version: 1,
                },
            }),
        };
        let published = ImportQuestionDto::from_domain(&asked);
        let settled = published
            .settled_without_answer
            .expect("a question a rule settled says so");
        assert_eq!(
            settled.code, "rule",
            "the same word the assessment puts on the row it settled"
        );
        assert!(
            !settled.explanation.is_empty(),
            "and a sentence to read out beside it, which decision 0035 requires"
        );
        assert!(
            published.answered_at.is_none(),
            "settled is not answered: he never spoke about this row"
        );
    }
}

/// The answer a forecast is asked about.
///
/// The same four fields `AnswerImportQuestionRequest` takes, minus `settles`,
/// and read by that type's own conversion rather than by a second one: what a
/// forecast describes is the standing decision an answer keeps, and `settles`
/// says how many lines the **answer** disposes of, which is a different fact
/// this call would have to either ignore or restate. A field silently ignored
/// is worse than a field that is not there.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PreviewAnswerRequest {
    /// One of the words the question published in its alternatives.
    pub answer: String,
    /// The owner's account on the other side, for `sent_to_own_account` and
    /// `received_from_own_account` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<Uuid>,
    /// Where a fee came from, for the `fee` answer only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<FeeOriginDto>,
    /// Which earning this was, for the `income` answer only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub income_kind: Option<IncomeKindDto>,
}

impl PreviewAnswerRequest {
    /// Conversion to the owner's decision, through the answering call's own
    /// reader.
    ///
    /// One reader, so a word this forecast accepts and the answering call
    /// refuses — or the other way round — is not representable.
    pub fn to_domain(&self) -> Result<Answer, Rejection> {
        AnswerImportQuestionRequest {
            answer: self.answer.clone(),
            settles: None,
            account: self.account,
            origin: self.origin,
            income_kind: self.income_kind,
        }
        .to_domain()
    }
}

/// One line of this import a standing decision would cover.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ForecastedLineDto {
    /// The line's position among what this import took, in submission order,
    /// stable across a re-reading. **Not the document's line number**, which is
    /// `locator` on the reading's own response.
    pub row: u32,
    /// What the source printed on it, in the shape an open question publishes.
    pub printed: PrintedRowDto,
    /// Whether this import is still waiting on an answer for it. `false` for a
    /// line already settled, and for one that raised no question.
    ///
    /// Never read on its own: `false` is those two situations and «the owner
    /// answered it» as well, and `now` is the field that says which.
    pub awaiting_answer: bool,
    /// What settles this line today, where anything does. Absent for a line
    /// nothing settles, which is the state the question was asked from.
    ///
    /// `now` on a movement already recorded says what the record holds today;
    /// this is the same thing for a line not yet recorded, and it is there for
    /// the same reason: what a standing decision would do to a line is only
    /// readable beside what is true of it now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub now: Option<QuestionSettlementDto>,
    /// Whether this line is settled whatever this standing decision does.
    ///
    /// `true` for a line the owner's own answer or his own account directory
    /// already settles: both are read before any standing decision of his is,
    /// so making one now leaves such a line exactly as it stands. It is still
    /// listed, because a line dropped from the list would read as one the
    /// condition does not cover — but it is not among what the sentence counts
    /// as what answering would settle.
    pub settled_regardless: bool,
}

/// One movement already recorded that a standing decision would cover.
///
/// It says the condition reaches the movement and what is recorded about it
/// today. It deliberately does **not** say what the movement would become:
/// which of the owner's standing decisions wins over a recorded fact is settled
/// by the version the store assigns when the decision is actually made, and a
/// second model of that here would drift into a plan he acted on.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ForecastedMovementDto {
    /// The fact, as `POST /v1/corrections` addresses it.
    pub event: Uuid,
    /// The account it is recorded on.
    pub account: Uuid,
    /// What the owner calls that account. Absent for an account his directory
    /// does not hold; never the identifier printed where a name belongs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The day it is effective on. Absent for a fact that carries none.
    #[serde(
        default,
        with = "iso_date::option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<String>, format = Date)]
    pub date: Option<Date>,
    /// The amount as a decimal string, with the sign the journal holds.
    pub amount: String,
    pub currency: CurrencyDto,
    /// What is recorded about it today, in the words a standing decision is
    /// written in. Absent for a fact no standing decision classifies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub now: Option<ClassifiedAsDto>,
}

/// Something the forecast could not decide either way, and why.
///
/// **Published rather than omitted.** A forecast that dropped these would read
/// as «nothing else is affected», silently, in the response the owner is about
/// to answer from.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct UndecidedDto {
    /// `unreadable_row` — a line of this import whose stored text this build
    /// cannot read at all; or `recorded_movements_would_not_fold` — nothing
    /// already recorded could be judged at all, because the whole of it could
    /// not be folded into what is currently in force. That last word carries no
    /// identifier, because it is about all of them at once, and where it appears
    /// `already_recorded` is empty for that reason and not because nothing is
    /// covered.
    pub state: String,
    /// The line of this import, for `unreadable_row`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row: Option<u32>,
    /// Why it could not be judged, in one sentence to read out to him.
    pub explanation: String,
}

impl UndecidedDto {
    #[must_use]
    pub fn from_domain(undecided: &Undecided) -> Self {
        let row = match undecided {
            Undecided::UnreadableRow { row } => Some(*row),
            Undecided::RecordedMovementsWouldNotFold => None,
        };
        Self {
            state: undecided.code().to_owned(),
            row,
            explanation: undecided.why().to_owned(),
        }
    }
}

/// What the standing decision one answer would keep would settle, before it
/// stands.
///
/// Nothing here has been written: no standing decision was made, nothing already
/// recorded was changed, and the question is as open as it was. It is the
/// counterpart of `POST /v1/category-rules/preview` for the other kind of
/// standing decision, and it keeps the same promise.
///
/// Correcting one movement and changing the standing decision behind it stay
/// two acts, and this call performs neither. What it removes is the discovery a
/// month later.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AnswerRuleForecastDto {
    /// `written` — answering under this token writes the standing decision;
    /// `for_his_adoption` — answering writes nothing through this route and
    /// publishes the proposal, which the separate reversible operation carries
    /// after the owner decides;
    /// `not_from_this_answer` — this answer is never kept as a standing
    /// decision, whoever gives it; `not_from_this_row` — this line prints
    /// nothing a later line could be matched against, so no token produces one.
    ///
    /// The last two both publish empty lists, and the word is what says which
    /// of the two reasons it is. They are different facts: the first is about
    /// the answer and a different answer to the same line may well keep one.
    pub state: String,
    /// The standing decision itself, in the exact body
    /// `POST /v1/classification-rules` takes. Present exactly when `state` is
    /// `written` or `for_his_adoption`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<ClassificationRuleRequest>,
    /// The lines of this import it would cover, in submission order, including
    /// the line asked about. Empty where `state` says no standing decision comes
    /// of this answer.
    pub in_this_import: Vec<ForecastedLineDto>,
    /// The movements already recorded that it would cover, in the order they
    /// are held.
    pub already_recorded: Vec<ForecastedMovementDto>,
    /// What could not be decided either way, each saying why. Always present,
    /// empty included: an absent list and an empty one would say the same thing
    /// about two different situations.
    pub undecided: Vec<UndecidedDto>,
    /// The whole of the above in one statement, to read out to him.
    ///
    /// It is `state`'s sentence as well as the counts': a client showing him a
    /// forecast shows him this rather than the word, and the two cannot come to
    /// disagree because one function composes the sentence off the word. Where
    /// the two lists are empty it says which of the reasons that is.
    pub notice: String,
}

impl AnswerRuleForecastDto {
    #[must_use]
    pub fn from_domain(forecast: &AnswerRuleForecast) -> Self {
        Self {
            state: forecast.stands.code().to_owned(),
            proposal: forecast
                .stands
                .proposed()
                .map(|proposed| ClassificationRuleRequest {
                    matcher: RuleMatcherDto::from_domain(&proposed.matcher),
                    outcome: ClassifiedAsDto::from_domain(classified_as(proposed.outcome)),
                    replaces: None,
                }),
            in_this_import: forecast
                .in_this_import
                .iter()
                .map(|line| ForecastedLineDto {
                    row: line.row,
                    printed: PrintedRowDto::from_domain(&line.printed),
                    awaiting_answer: line.awaiting_answer,
                    now: line.now.as_ref().map(QuestionSettlementDto::from_domain),
                    settled_regardless: line.settled_regardless(),
                })
                .collect(),
            already_recorded: forecast
                .already_recorded
                .iter()
                .map(|movement| ForecastedMovementDto {
                    event: movement.event.0,
                    account: movement.account.inner(),
                    title: movement.title.clone(),
                    date: movement.date,
                    amount: minor_amount(movement.amount_minor, movement.currency),
                    currency: CurrencyDto::from_domain(movement.currency),
                    now: movement.now.clone().map(ClassifiedAsDto::from_domain),
                })
                .collect(),
            undecided: forecast
                .undecided
                .iter()
                .map(UndecidedDto::from_domain)
                .collect(),
            notice: forecast.notice.clone(),
        }
    }
}

/// Accounts seen by one connected broker access, including when none are visible.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct BrokerAccountsDto {
    pub broker: String,
    pub accounts: Vec<BrokerAccountDto>,
}

/// Source metadata is preserved as supplied; no business meaning is inferred.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct BrokerAccountDto {
    pub broker_account: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub account_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opened: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed: Option<String>,
    pub bound_account: Option<uuid::Uuid>,
}

/// Request body to close a contour's calendar month (ALX-5813).
#[derive(Debug, Default, serde::Deserialize, utoipa::ToSchema)]
pub struct ClosePeriodRequest {
    #[serde(default)]
    pub note: Option<String>,
}

/// Request body to confirm no operations occurred for the remainder of a month (ALX-5813).
#[derive(Debug, Default, serde::Deserialize, utoipa::ToSchema)]
pub struct RecordNoActivityRequest {
    #[serde(default)]
    pub note: Option<String>,
}

/// Recorded closure of a contour's calendar month (ALX-5813).
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct ClosedPeriodDto {
    pub contour: uuid::Uuid,
    pub contour_version: u32,
    pub period: String,
    pub closed_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl ClosedPeriodDto {
    pub fn from_domain(closed: &iaam_core::period_close::ClosedPeriod) -> Self {
        Self {
            contour: closed.contour.0,
            contour_version: closed.contour_version.0,
            period: closed.period.to_string(),
            closed_at: closed
                .closed_at
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_else(|_| closed.closed_at.to_string()),
            note: closed.note.clone(),
        }
    }
}

/// Explicit confirmation that an account had no operations for the remainder of a month (ALX-5813).
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct NoActivityConfirmationDto {
    pub contour: uuid::Uuid,
    pub account: uuid::Uuid,
    pub period: String,
    pub recorded_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl NoActivityConfirmationDto {
    pub fn from_domain(c: &iaam_core::period_close::NoActivityConfirmation) -> Self {
        Self {
            contour: c.contour.0,
            account: c.account.inner(),
            period: c.period.to_string(),
            recorded_at: c
                .recorded_at
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_else(|_| c.recorded_at.to_string()),
            note: c.note.clone(),
        }
    }
}

/// Gate 1 blocker: undecomposed outflow rows in the contour for the period (ALX-5813).
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct UndecomposedOutflowBlockerDto {
    pub account: uuid::Uuid,
    pub currency: CurrencyDto,
    pub cause: String,
    pub count: u64,
    pub amount: String,
}

/// Gate 2 blocker: active contour account with last effective date before period end (ALX-5813).
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct StaleAccountBlockerDto {
    pub account: uuid::Uuid,
    pub last_effective_date: Option<String>,
    pub expected_through: String,
}

/// Gate 3 blocker: unpaired internal transfer inside the contour (ALX-5813).
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UnpairedTransferBlockerDto {
    UnpairedLeg {
        event: uuid::Uuid,
        account: uuid::Uuid,
        date: String,
        leg_kind: String,
        currency: CurrencyDto,
        amount: String,
    },
    CandidatePair {
        outgoing_event: uuid::Uuid,
        incoming_event: uuid::Uuid,
        from_account: uuid::Uuid,
        to_account: uuid::Uuid,
        outgoing_date: String,
        incoming_date: String,
        currency: CurrencyDto,
        amount: String,
    },
}

/// Structured blockers across all three period-close gates (ALX-5813).
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct PeriodCloseBlockersDto {
    pub undecomposed_outflows: Vec<UndecomposedOutflowBlockerDto>,
    pub stale_accounts: Vec<StaleAccountBlockerDto>,
    pub unpaired_transfers: Vec<UnpairedTransferBlockerDto>,
}

/// Full readiness status for closing a contour's calendar month (ALX-5813).
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct PeriodCloseStatusDto {
    pub contour: uuid::Uuid,
    pub contour_version: u32,
    pub period: String,
    pub can_close: bool,
    pub closed: Option<ClosedPeriodDto>,
    pub blockers: PeriodCloseBlockersDto,
    pub no_activity_confirmations: Vec<NoActivityConfirmationDto>,
}

impl PeriodCloseStatusDto {
    pub fn from_domain(status: &iaam_core::period_close::PeriodCloseStatus) -> Self {
        use iaam_core::period_close::{UnpairedLegKind, UnpairedTransferBlocker};
        use iaam_core::projection::money_flow::UndecomposedCause;

        let undecomposed_outflows = status
            .blockers
            .undecomposed_outflows
            .iter()
            .map(|b| UndecomposedOutflowBlockerDto {
                account: b.account.inner(),
                currency: CurrencyDto::from_domain(b.currency),
                cause: match b.cause {
                    UndecomposedCause::NoRuleMatched => "no_rule_matched".to_owned(),
                    UndecomposedCause::ExternalTransfer => "external_transfer".to_owned(),
                },
                count: b.count,
                amount: decimal_amount(b.amount),
            })
            .collect();

        let stale_accounts = status
            .blockers
            .stale_accounts
            .iter()
            .map(|b| StaleAccountBlockerDto {
                account: b.account.inner(),
                last_effective_date: b.last_effective_date.map(|d| d.to_string()),
                expected_through: b.expected_through.to_string(),
            })
            .collect();

        let unpaired_transfers = status
            .blockers
            .unpaired_transfers
            .iter()
            .map(|b| match b {
                UnpairedTransferBlocker::UnpairedLeg {
                    event,
                    account,
                    date,
                    kind,
                    amount,
                } => UnpairedTransferBlockerDto::UnpairedLeg {
                    event: event.0,
                    account: account.inner(),
                    date: date.to_string(),
                    leg_kind: match kind {
                        UnpairedLegKind::OwnAccountMovement => "own_account_movement".to_owned(),
                        UnpairedLegKind::UnresolvedOwnAccountMovement => {
                            "unresolved_own_account_movement".to_owned()
                        }
                    },
                    currency: CurrencyDto::from_domain(amount.currency()),
                    amount: decimal_amount(*amount),
                },
                UnpairedTransferBlocker::CandidatePair {
                    outgoing_event,
                    incoming_event,
                    from_account,
                    to_account,
                    outgoing_date,
                    incoming_date,
                    amount,
                } => UnpairedTransferBlockerDto::CandidatePair {
                    outgoing_event: outgoing_event.0,
                    incoming_event: incoming_event.0,
                    from_account: from_account.inner(),
                    to_account: to_account.inner(),
                    outgoing_date: outgoing_date.to_string(),
                    incoming_date: incoming_date.to_string(),
                    currency: CurrencyDto::from_domain(amount.currency()),
                    amount: decimal_amount(*amount),
                },
            })
            .collect();

        Self {
            contour: status.contour.0,
            contour_version: status.contour_version.0,
            period: status.period.to_string(),
            can_close: status.can_close,
            closed: status.closed.as_ref().map(ClosedPeriodDto::from_domain),
            blockers: PeriodCloseBlockersDto {
                undecomposed_outflows,
                stale_accounts,
                unpaired_transfers,
            },
            no_activity_confirmations: status
                .no_activity_confirmations
                .iter()
                .map(NoActivityConfirmationDto::from_domain)
                .collect(),
        }
    }
}
