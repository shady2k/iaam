//! Snapshot-based log projections (§3.1).
//!
//! “The entire log in memory” is the default, not an architectural invariant.
//! Therefore, the public interface supports snapshots from the outset:
//! [`project`] builds one from scratch, [`advance`] advances an existing one,
//! and full recomputation remains the reference for the incremental path.
//!
//! Snapshots and the cache are stored by the **wrapper**: the core remains stateless.

pub mod active_instruments;
pub mod balances;
pub mod flows;
pub mod income;
pub mod invariants;
pub mod lots;
pub mod money_flow;
pub mod offers;
pub mod ownership;
pub mod state;
pub mod stated_securities;

pub use active_instruments::active_instruments;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::contour::{ContourDefinition, ContourId, ContourVersion};
use crate::dates::EffectiveOrder;
use crate::event::Event;
use crate::event::corporate_action::{
    BasisTransferRule, CorporateAction, FractionalTreatment, SplitRatio,
};
use crate::event::correction::{CorrectionError, resolve};
use crate::event::kind::EventKind;
use crate::event::quantity::{self, QuantityCut};
use crate::event::source_row::SplitRefusalReason;
use crate::ids::InstrumentId;
use crate::instrument::InstrumentKind;
use crate::money::Quantity;
use crate::rules::{LotRuleVersion, RuleRegistry};
use balances::{BalanceError, Balances, PositionKey};
use flows::FlowError;
use income::IncomeError;
use invariants::{InvariantReport, InvariantViolation};
use lots::{LotBook, LotError, LotKey, PositionFailure, UnprojectedPosition};
use state::{LedgerState, StateHash};
use time::Date;

/// Projection format version. A snapshot built by another version
/// cannot be advanced: the meaning of its fields may have changed.
///
/// Version 7: face value was removed from the lot, and the prefix fingerprint covers
/// the event contents (`prefix_digest/v2`). Version 8 incorporates source-time
/// ordering. Version 9 retains received income totals by account and kind.
/// Version 13: marks cash for confirmed bond trades without accrued interest
/// as unprojected instead of trusting a zero-substituted cash leg.
/// Older snapshots are incompatible and trigger a full recomputation.
pub const PROJECTION_VERSION: u32 = 13;

/// Immutable projection input: scope boundaries, rule versions, and instrument kinds.
///
/// `Debug` is not derived: `RuleRegistry` stores strategy trait objects
/// that do not and cannot have a debug representation.
#[derive(Clone, Copy)]
pub struct ProjectionContext<'a> {
    pub contour: &'a ContourDefinition,
    pub rules: &'a RuleRegistry,
    pub lot_rule: LotRuleVersion,
    pub instrument_kinds: &'a BTreeMap<InstrumentId, InstrumentKind>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProjectionError {
    #[error("snapshot was built by projection version {found}, current version is {expected}")]
    SnapshotVersionMismatch { expected: u32, found: u32 },
    #[error(
        "snapshot fingerprint does not match its state: snapshot was assembled without the core"
    )]
    SnapshotFingerprintMismatch,
    #[error(
        "snapshot was built for scope {snapshot_contour:?} version {snapshot_version:?}, \
         requested {requested_contour:?} version {requested_version:?}"
    )]
    SnapshotContourMismatch {
        snapshot_contour: ContourId,
        snapshot_version: ContourVersion,
        requested_contour: ContourId,
        requested_version: ContourVersion,
    },
    #[error("snapshot was built with disposal rule {snapshot:?}, requested {requested:?}")]
    SnapshotRuleMismatch {
        snapshot: LotRuleVersion,
        requested: LotRuleVersion,
    },
    #[error(
        "the active log up to the snapshot boundary has changed: the snapshot cannot be advanced, \
         a full recomputation is required"
    )]
    PrefixChanged {
        expected: StateHash,
        found: StateHash,
    },
    #[error(transparent)]
    Correction(#[from] CorrectionError),
    #[error(transparent)]
    Balance(#[from] BalanceError),
    #[error(transparent)]
    Lot(#[from] LotError),
    #[error(transparent)]
    Flow(#[from] FlowError),
    #[error(transparent)]
    Income(#[from] IncomeError),
    #[error(transparent)]
    Invariant(#[from] InvariantViolation),
}

impl ProjectionError {
    /// Machine-readable code for APIs and logs.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::SnapshotVersionMismatch { .. } => "snapshot_version_mismatch",
            Self::SnapshotFingerprintMismatch => "snapshot_fingerprint_mismatch",
            Self::SnapshotContourMismatch { .. } => "snapshot_contour_mismatch",
            Self::SnapshotRuleMismatch { .. } => "snapshot_rule_mismatch",
            Self::PrefixChanged { .. } => "prefix_changed",
            Self::Correction(_) => "correction",
            Self::Balance(_) => "balance",
            Self::Lot(_) => "lot",
            Self::Flow(_) => "flow",
            Self::Income(_) => "income",
            Self::Invariant(_) => "invariant",
        }
    }

    /// Distinguishes an invariant violation from incomplete input (§15.2).
    #[must_use]
    pub const fn is_invariant_violation(&self) -> bool {
        matches!(self, Self::Invariant(_))
    }
}

/// State snapshot at the `through` boundary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    projection_version: u32,
    contour: ContourId,
    contour_version: ContourVersion,
    lot_rule: LotRuleVersion,
    through: Option<EffectiveOrder>,
    state: LedgerState,
    fingerprint: StateHash,
    /// Fingerprint of the active log folded into this snapshot.
    prefix_digest: StateHash,
}

impl Snapshot {
    #[must_use]
    pub const fn projection_version(&self) -> u32 {
        self.projection_version
    }

    #[must_use]
    pub const fn contour(&self) -> ContourId {
        self.contour
    }

    #[must_use]
    pub const fn contour_version(&self) -> ContourVersion {
        self.contour_version
    }

    #[must_use]
    pub const fn lot_rule(&self) -> LotRuleVersion {
        self.lot_rule
    }

    #[must_use]
    pub const fn through(&self) -> Option<EffectiveOrder> {
        self.through
    }

    #[must_use]
    pub const fn state(&self) -> &LedgerState {
        &self.state
    }

    #[must_use]
    pub const fn fingerprint(&self) -> StateHash {
        self.fingerprint
    }

    /// Fingerprint of the folded log prefix. Distinguishes
    /// “the log is unchanged” from “the log changed before the snapshot boundary”.
    #[must_use]
    pub const fn prefix_digest(&self) -> StateHash {
        self.prefix_digest
    }
}

/// Decomposed snapshot.
///
/// Exists for storage: the snapshot is stored in the database in parts and
/// assembled again. The core verifies a snapshot assembled this way
/// using its fingerprint—the wrapper may have assembled it incorrectly or incompletely.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotParts {
    pub projection_version: u32,
    pub contour: ContourId,
    pub contour_version: ContourVersion,
    pub lot_rule: LotRuleVersion,
    pub through: Option<EffectiveOrder>,
    pub state: LedgerState,
    pub fingerprint: StateHash,
    pub prefix_digest: StateHash,
}

impl Snapshot {
    /// Assembles a snapshot from stored parts. The fingerprint is **not** recomputed:
    /// the point of the check in `advance` is precisely to compare the declared
    /// fingerprint against the actual state.
    #[must_use]
    pub fn restore(parts: SnapshotParts) -> Self {
        Self {
            projection_version: parts.projection_version,
            contour: parts.contour,
            contour_version: parts.contour_version,
            lot_rule: parts.lot_rule,
            through: parts.through,
            state: parts.state,
            fingerprint: parts.fingerprint,
            prefix_digest: parts.prefix_digest,
        }
    }

    #[must_use]
    pub fn into_parts(self) -> SnapshotParts {
        SnapshotParts {
            projection_version: self.projection_version,
            contour: self.contour,
            contour_version: self.contour_version,
            lot_rule: self.lot_rule,
            through: self.through,
            state: self.state,
            fingerprint: self.fingerprint,
            prefix_digest: self.prefix_digest,
        }
    }
}

/// Projection result: a snapshot plus the list of verified invariants.
#[derive(Debug, Clone, PartialEq)]
pub struct Projection {
    snapshot: Snapshot,
    invariants: InvariantReport,
}

impl Projection {
    #[must_use]
    pub const fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    #[must_use]
    pub const fn state(&self) -> &LedgerState {
        self.snapshot.state()
    }

    #[must_use]
    pub const fn invariants(&self) -> &InvariantReport {
        &self.invariants
    }

    #[must_use]
    pub fn into_snapshot(self) -> Snapshot {
        self.snapshot
    }
}

/// Full recomputation from scratch. The reference for [`advance`].
pub fn project(events: &[Event], ctx: &ProjectionContext) -> Result<Projection, ProjectionError> {
    project_through(events, ctx, Date::MAX)
}

/// Replay both accounting and security effects through their own date axes.
/// Pass the correction-complete candidate journal, not an accounting pre-cut.
pub fn project_through(
    events: &[Event],
    ctx: &ProjectionContext,
    as_of: Date,
) -> Result<Projection, ProjectionError> {
    let effective = resolve(events)?;
    let state = LedgerState::new(LotBook::new(ctx.lot_rule));
    if effective
        .iter()
        .any(|event| quantity::uses_exchange_clock(event) || legacy_terms(event).is_some())
    {
        let (state, accounting) = replay_axes(state, &effective, as_of, ctx, false)?;
        let invariants = invariants::check(&state, &events_through(&effective, as_of))?;
        return Ok(projection_from(state, &accounting, ctx, invariants));
    }
    let end = effective.partition_point(|event| event.order.date() <= as_of);
    fold(state, &[], &effective[..end], ctx)
}

/// Replays the journal for a returns report with incomplete lot history.
/// The result can carry position failures and has no persistable snapshot.
pub fn project_for_returns(
    events: &[Event],
    ctx: &ProjectionContext,
) -> Result<LedgerState, ProjectionError> {
    project_for_returns_through(events, ctx, Date::MAX)
}

pub fn project_for_returns_through(
    events: &[Event],
    ctx: &ProjectionContext,
    as_of: Date,
) -> Result<LedgerState, ProjectionError> {
    let effective = resolve(events)?;
    let mut state = LedgerState::new(LotBook::new(ctx.lot_rule));
    if effective
        .iter()
        .any(|event| quantity::uses_exchange_clock(event) || legacy_terms(event).is_some())
    {
        let (state, _) = replay_axes(state, &effective, as_of, ctx, true)?;
        invariants::check(&state, &events_through(&effective, as_of))?;
        return Ok(state);
    }
    let end = effective.partition_point(|event| event.order.date() <= as_of);
    apply_events(
        &mut state,
        &effective[..end],
        ctx,
        LotBook::apply_for_returns,
    )?;
    invariants::check(&state, &effective[..end])?;
    Ok(state)
}

/// Advances a snapshot using a **full log slice**.
///
/// Takes the same slice as [`project`], not a “batch of new events”.
/// This is not a convenience but a correctness requirement: an event added
/// retroactively before the snapshot boundary changes neither the boundary nor the state
/// of the snapshot. A caller that selects “everything after the boundary” will silently
/// miss such an event—and obtain plausible but incorrect
/// balances, lots, and returns. Code review confirmed this: this exact bug was
/// present in the first revision of this module.
///
/// Therefore, the core determines whether the snapshot is applicable: it folds
/// the active set, compares the prefix fingerprint, and advances the state
/// only with events beyond the boundary. A prefix mismatch is not an operational error,
/// but a signal that “a full recomputation is required”; reversing an event within the snapshot
/// appears exactly this way because it removes the event from the active set.
pub fn advance(
    previous: &Snapshot,
    events: &[Event],
    ctx: &ProjectionContext,
) -> Result<Projection, ProjectionError> {
    if previous.projection_version != PROJECTION_VERSION {
        return Err(ProjectionError::SnapshotVersionMismatch {
            expected: PROJECTION_VERSION,
            found: previous.projection_version,
        });
    }
    if previous.contour != ctx.contour.id() || previous.contour_version != ctx.contour.version() {
        return Err(ProjectionError::SnapshotContourMismatch {
            snapshot_contour: previous.contour,
            snapshot_version: previous.contour_version,
            requested_contour: ctx.contour.id(),
            requested_version: ctx.contour.version(),
        });
    }
    if previous.lot_rule != ctx.lot_rule {
        return Err(ProjectionError::SnapshotRuleMismatch {
            snapshot: previous.lot_rule,
            requested: ctx.lot_rule,
        });
    }
    if previous.state.fingerprint() != previous.fingerprint {
        return Err(ProjectionError::SnapshotFingerprintMismatch);
    }

    let effective = resolve(events)?;
    if events
        .iter()
        .any(|event| quantity::uses_exchange_clock(event) || legacy_terms(event).is_some())
    {
        return project(events, ctx);
    }
    let split = match previous.through {
        None => 0,
        Some(through) => effective.partition_point(|event| event.order <= through),
    };
    let (prefix, suffix) = effective.split_at(split);

    let found = state::prefix_digest_with_kinds(prefix, ctx.instrument_kinds);
    if found != previous.prefix_digest {
        return Err(ProjectionError::PrefixChanged {
            expected: previous.prefix_digest,
            found,
        });
    }

    fold(previous.state.clone(), prefix, suffix, ctx)
}

/// Applies the active event set to the state.
///
/// Three independent log readers—balances, lots, and flows—are invoked
/// in sequence for each event. They intentionally share no helper functions:
/// the invariant “the sum of lots equals the position” holds precisely
/// because of this independence (§15.4).
fn fold(
    mut state: LedgerState,
    already_applied: &[&Event],
    effective: &[&Event],
    ctx: &ProjectionContext,
) -> Result<Projection, ProjectionError> {
    apply_events(&mut state, effective, ctx, LotBook::apply)?;

    // Invariants are checked against the entire active set, not only
    // the advanced portion: the state is shared, and the violation may have come
    // from a snapshot that the core is not required to trust (§15.2).
    let all: Vec<&Event> = already_applied
        .iter()
        .chain(effective.iter())
        .copied()
        .collect();
    let invariants = invariants::check(&state, &all)?;
    Ok(projection_from(state, &all, ctx, invariants))
}

fn projection_from(
    state: LedgerState,
    accounting: &[&Event],
    ctx: &ProjectionContext,
    invariants: InvariantReport,
) -> Projection {
    let fingerprint = state.fingerprint();
    let prefix_digest = state::prefix_digest_with_kinds(accounting, ctx.instrument_kinds);
    Projection {
        snapshot: Snapshot {
            projection_version: PROJECTION_VERSION,
            contour: ctx.contour.id(),
            contour_version: ctx.contour.version(),
            lot_rule: ctx.lot_rule,
            through: accounting.last().map(|event| event.order),
            state,
            fingerprint,
            prefix_digest,
        },
        invariants,
    }
}

/// A streaming position and lot fold for an already sorted quantity history.
/// It does not require a separate replay for each proposed split or transfer.
#[derive(Debug, Clone)]
pub struct QuantityFold {
    balances: Balances,
    book: LotBook,
    untimed_api: BTreeMap<PositionKey, Date>,
    last_movement: BTreeMap<PositionKey, Date>,
}

impl QuantityFold {
    #[must_use]
    pub fn new(ctx: &ProjectionContext) -> Self {
        Self::with_rule(ctx.lot_rule)
    }

    #[must_use]
    pub fn with_rule(lot_rule: LotRuleVersion) -> Self {
        Self {
            balances: Balances::new(),
            book: LotBook::new(lot_rule),
            untimed_api: BTreeMap::new(),
            last_movement: BTreeMap::new(),
        }
    }

    #[must_use]
    pub const fn balances(&self) -> &Balances {
        &self.balances
    }

    #[must_use]
    pub const fn book(&self) -> &LotBook {
        &self.book
    }

    pub fn apply(&mut self, event: &Event, ctx: &ProjectionContext) -> Result<(), ProjectionError> {
        self.apply_with_rules(event, ctx.rules)
    }

    pub fn apply_with_rules(
        &mut self,
        event: &Event,
        rules: &RuleRegistry,
    ) -> Result<(), ProjectionError> {
        self.apply_effect(event, rules, true)
    }

    /// Check both the consolidated position and every existing lot, before changing either.
    pub fn preflight_split(
        &self,
        event: &Event,
    ) -> Result<Option<PositionFailure>, ProjectionError> {
        let EventKind::CorporateAction {
            action:
                CorporateAction::Split {
                    instrument,
                    effective_date,
                    ratio,
                    ..
                },
        } = event.kind
        else {
            return Ok(None);
        };
        let key = PositionKey {
            account: event.account,
            instrument,
        };
        let lot = lot_key(key);
        let source = event.provenance.source();
        if let Some(failure) = self.book.unprojected_position(&lot) {
            // The refusal must be a split refusal carrying this boundary, not
            // whatever ordinary lot failure happened to be recorded first: an
            // untyped failure excludes only the lots, so the balance would be
            // rebuilt from trade legs and a later purchase would publish a
            // quantity the split never touched. Keeping the split shape with
            // its date and source blocks every dependent quantity.
            return Ok(Some(if failure.reason.split_boundary().is_some() {
                failure.reason
            } else {
                PositionFailure::SplitUnitsUnknown {
                    source,
                    effective_date,
                }
            }));
        }
        if self
            .untimed_api
            .get(&key)
            .is_some_and(|&day| day.next_day().is_some_and(|next| next >= effective_date))
        {
            return Ok(Some(PositionFailure::SplitUnitsUnknown {
                source,
                effective_date,
            }));
        }
        Ok(if !self.balances.split_quantity_is_exact(&key, ratio) {
            Some(PositionFailure::SplitQuantityNotRepresentable {
                source,
                effective_date,
            })
        } else if !self.book.split_lots_are_exact(&lot, ratio) {
            Some(PositionFailure::SplitLotNotRepresentable {
                source,
                effective_date,
            })
        } else {
            None
        })
    }

    /// Test a legacy conversion against the complete pre-boundary state. The
    /// caller still establishes that the event was before all same-day trades.
    pub fn legacy_split_matches(
        &self,
        event: &Event,
        expected: SplitRatio,
    ) -> Result<bool, ProjectionError> {
        let Some((key, day, before, after, ratio)) = legacy_terms(event) else {
            return Ok(false);
        };
        Ok(ratio == Some(expected)
            && self.last_movement.get(&key).is_none_or(|last| *last < day)
            && self.balances.position(&key) == Some(before)
            && expected.apply(before) == Some(after)
            && !self.book.is_unprojected(&lot_key(key))
            && self.book.split_lots_are_exact(&lot_key(key), expected))
    }

    fn refuse(&mut self, event: &Event, key: PositionKey, reason: PositionFailure) {
        self.book.exclude(UnprojectedPosition {
            event: event.id,
            key: lot_key(key),
            reason,
        });
        self.balances.exclude_position(key);
    }

    fn apply_effect(
        &mut self,
        event: &Event,
        rules: &RuleRegistry,
        partial: bool,
    ) -> Result<(), ProjectionError> {
        let refusal_rows = quantity::split_refusals(event);
        if !refusal_rows.is_empty() {
            for row in refusal_rows {
                let Some(split) = &row.split else { continue };
                let source = row.key.source;
                let effective_date = split.effective_date;
                let reason = match split.reason {
                    SplitRefusalReason::Unknown => PositionFailure::SplitUnitsUnknown {
                        source,
                        effective_date,
                    },
                    SplitRefusalReason::QuantityNotRepresentable => {
                        PositionFailure::SplitQuantityNotRepresentable {
                            source,
                            effective_date,
                        }
                    }
                    SplitRefusalReason::LotNotRepresentable => {
                        PositionFailure::SplitLotNotRepresentable {
                            source,
                            effective_date,
                        }
                    }
                    SplitRefusalReason::EquivalentInvalidated => {
                        PositionFailure::SplitEquivalentInvalidated {
                            source,
                            effective_date,
                        }
                    }
                };
                self.refuse(
                    event,
                    PositionKey {
                        account: event.account,
                        instrument: split.instrument,
                    },
                    reason,
                );
            }
            return Ok(());
        }
        if let EventKind::CorporateAction {
            action:
                CorporateAction::Split {
                    instrument,
                    effective_date,
                    ratio,
                    ..
                },
        } = event.kind
        {
            let key = PositionKey {
                account: event.account,
                instrument,
            };
            self.balances.observe_split(
                key,
                effective_date,
                event.provenance.source(),
                Some(ratio),
            );
            if let Some(reason) = self.preflight_split(event)? {
                self.refuse(event, key, reason);
                return Ok(());
            }
        }
        if let Some((key, day, _, _, ratio)) = legacy_terms(event) {
            self.balances
                .observe_split(key, day, event.provenance.source(), ratio);
            if let Some(ratio) = ratio
                && self.legacy_split_matches(event, ratio)?
            {
                self.apply_effect(
                    &Event {
                        kind: EventKind::CorporateAction {
                            action: CorporateAction::Split {
                                instrument: key.instrument,
                                effective_date: day,
                                ratio,
                                identity: None,
                            },
                        },
                        legs: Vec::new(),
                        ..event.clone()
                    },
                    rules,
                    partial,
                )?;
            } else {
                self.refuse(
                    event,
                    key,
                    PositionFailure::SplitEquivalentInvalidated {
                        source: event.provenance.source(),
                        effective_date: day,
                    },
                );
            }
            return Ok(());
        }
        for leg in &event.legs {
            let Some(instrument) = leg.instrument.filter(|_| leg.quantity.is_some()) else {
                continue;
            };
            let key = PositionKey {
                account: leg.account,
                instrument,
            };
            let day = quantity::day(event);
            self.last_movement.insert(key, day);
            let untimed = quantity::moment(event).is_none() && event.order.source_time().is_none();
            if untimed && quantity::uses_exchange_clock(event) {
                self.untimed_api.insert(key, day);
            }
            if untimed
                && let Some((effective_date, source)) = self.balances.position_boundary(&key)
                && day == effective_date
            {
                self.refuse(
                    event,
                    key,
                    PositionFailure::SplitUnitsUnknown {
                        source,
                        effective_date,
                    },
                );
            }
        }
        if partial || affected_by_split_refusal(event, &self.book) {
            self.book.apply_for_returns(event, rules)?;
        } else {
            self.book.apply(event, rules)?;
        }
        self.balances.apply_positions(event, |key| {
            self.book
                .unprojected_position(&lot_key(key))
                .is_some_and(|failure| failure.reason.split_boundary().is_some())
        })?;
        // A conversion downstream from an unsupported pair can exclude its other side.
        if let EventKind::CorporateAction {
            action:
                CorporateAction::Conversion {
                    predecessor,
                    successor,
                    ..
                },
        } = event.kind
            && affected_by_split_refusal(event, &self.book)
        {
            for instrument in [predecessor, successor] {
                self.balances.exclude_position(PositionKey {
                    account: event.account,
                    instrument,
                });
            }
        }
        Ok(())
    }
}

fn affected_by_split_refusal(event: &Event, book: &LotBook) -> bool {
    event
        .legs
        .iter()
        .filter_map(|leg| {
            leg.instrument.map(|instrument| LotKey {
                account: leg.account,
                instrument,
            })
        })
        .any(|key| {
            book.unprojected_position(&key)
                .is_some_and(|failure| failure.reason.split_boundary().is_some())
        })
}

fn lot_key(key: PositionKey) -> LotKey {
    LotKey {
        account: key.account,
        instrument: key.instrument,
    }
}

type LegacyTerms = (PositionKey, Date, Quantity, Quantity, Option<SplitRatio>);

#[must_use]
pub fn is_legacy_split(event: &Event) -> bool {
    legacy_terms(event).is_some()
}

fn legacy_terms(event: &Event) -> Option<LegacyTerms> {
    let EventKind::CorporateAction {
        action:
            CorporateAction::Conversion {
                predecessor,
                successor,
                quantity_in,
                quantity_out,
                effective_date,
                ratio,
                basis_transfer: BasisTransferRule::CarryOver,
                compensation: None,
                fractional: FractionalTreatment::NotApplicable,
                ..
            },
    } = event.kind
    else {
        return None;
    };
    if predecessor != successor || event.order.date() != effective_date {
        return None;
    }
    let value = ratio.inner().normalize();
    let exact_ratio = 10_u32
        .checked_pow(value.scale())
        .and_then(|before| SplitRatio::new(before, u32::try_from(value.mantissa()).ok()?));
    Some((
        PositionKey {
            account: event.account,
            instrument: predecessor,
        },
        effective_date,
        quantity_in,
        quantity_out,
        exact_ratio,
    ))
}

fn events_through<'a>(effective: &[&'a Event], as_of: Date) -> Vec<&'a Event> {
    effective
        .iter()
        .copied()
        .filter(|event| {
            event.order.date() <= as_of
                || quantity::has_effect(event)
                    && quantity::includes(event, QuantityCut::Through(as_of))
        })
        .collect()
}

fn replay_axes<'a>(
    mut state: LedgerState,
    effective: &[&'a Event],
    as_of: Date,
    ctx: &ProjectionContext,
    partial: bool,
) -> Result<(LedgerState, Vec<&'a Event>), ProjectionError> {
    let accounting: Vec<_> = effective
        .iter()
        .copied()
        .filter(|event| event.order.date() <= as_of)
        .collect();
    let mut fold = QuantityFold::new(ctx);
    for event in &accounting {
        fold.balances
            .apply_cash_with_kinds(event, ctx.instrument_kinds)?;
        state.parts_mut().2.apply(event, ctx.contour)?;
        state.income_mut().apply(event)?;
        state.prices_mut().observe(event);
        state.observe(event);
    }
    let mut lot_effects: Vec<_> = effective
        .iter()
        .copied()
        .filter(|event| {
            if quantity::has_effect(event) {
                quantity::includes(event, QuantityCut::Through(as_of))
            } else {
                event.order.date() <= as_of
            }
        })
        .collect();
    quantity::sort(&mut lot_effects);
    for event in lot_effects {
        fold.apply_effect(event, ctx.rules, partial)?;
    }
    state.set_quantity(fold.balances, fold.book);
    Ok((state, accounting))
}

fn apply_events(
    state: &mut LedgerState,
    effective: &[&Event],
    ctx: &ProjectionContext,
    apply_lots: fn(&mut LotBook, &Event, &RuleRegistry) -> Result<(), LotError>,
) -> Result<(), ProjectionError> {
    for event in effective {
        let (balances, book, flows) = state.parts_mut();
        balances.apply_with_kinds(event, ctx.instrument_kinds)?;
        apply_lots(book, event, ctx.rules)?;
        flows.apply(event, ctx.contour)?;
        state.income_mut().apply(event)?;
        // The asset snapshot uses the same price board without a lot projection.
        state.prices_mut().observe(event);
        state.observe(event);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contour::{ContourId, ContourVersion};
    use crate::event::Relation;
    use crate::event::kind::{EventKind, IncomeKind, TradeSide};
    use crate::event::leg::Leg;
    use crate::event::test_support::event_with;
    use crate::ids::{AccountId, CustodyId, InstrumentId};
    use crate::money::{CurrencyCode, Money, PostedMinor, Quantity};
    use crate::numeric::decimal::Dec;
    use crate::rules::RuleRegistry;
    use rust_decimal::Decimal;
    use time::macros::{date, time};

    fn rub(minor: i64) -> Money {
        Money::new(PostedMinor::new(minor), CurrencyCode::Rub)
    }

    fn qty(units: i64) -> Quantity {
        Quantity(Dec::new(Decimal::from(units)))
    }

    fn contour_of(account: AccountId) -> ContourDefinition {
        ContourDefinition::new(ContourId::new_random(), ContourVersion(1), [account])
    }

    fn deposits(account: AccountId) -> Vec<Event> {
        (1..=4)
            .map(|i| {
                let amount = rub(i64::from(i) * 10_000);
                event_with(
                    account,
                    date!(2025 - 01 - 01) + time::Duration::days(i64::from(i)),
                    i,
                    EventKind::CashIn { amount },
                    vec![Leg::cash(account, amount)],
                )
            })
            .collect()
    }

    #[test]
    fn a_snapshot_reports_its_version_and_its_boundary() {
        // The projection version and snapshot boundary form the storage contract: based on them
        // the wrapper decides whether the snapshot is usable at all. A silent zero
        // instead of the version would make an unusable snapshot usable.
        let account = AccountId::new_random();
        let contour = contour_of(account);
        let rules = RuleRegistry::with_defaults();
        let ctx = ProjectionContext {
            contour: &contour,
            rules: &rules,
            lot_rule: LotRuleVersion(1),
            instrument_kinds: &std::collections::BTreeMap::new(),
        };

        let empty = project(&[], &ctx).unwrap();
        assert_eq!(empty.snapshot.projection_version(), PROJECTION_VERSION);
        assert_eq!(
            empty.snapshot.through(),
            None,
            "an empty log has no boundary"
        );

        let events = deposits(account);
        let full = project(&events, &ctx).unwrap();
        assert_eq!(full.snapshot.projection_version(), PROJECTION_VERSION);
        assert_eq!(
            full.snapshot.through(),
            Some(events[3].order),
            "the boundary is the order of the last active event"
        );

        // A snapshot loaded from storage carries ITS OWN version, not the version
        // of the current code: rejection with
        // `SnapshotVersionMismatch` depends on exactly this distinction. An accessor returning a constant
        // would make a snapshot from another version usable.
        let foreign = Snapshot::restore(SnapshotParts {
            projection_version: PROJECTION_VERSION + 41,
            ..full.snapshot.into_parts()
        });
        assert_eq!(foreign.projection_version(), PROJECTION_VERSION + 41);
        assert!(matches!(
            advance(&foreign, &events, &ctx),
            Err(ProjectionError::SnapshotVersionMismatch { .. })
        ));
    }

    #[test]
    fn only_an_invariant_violation_is_reported_as_one() {
        // §15.2 requires distinguishing an invariant violation from incomplete input:
        // the former invalidates the report, while the latter marks it as uncomputable.
        let mismatched = ProjectionError::SnapshotRuleMismatch {
            snapshot: LotRuleVersion(1),
            requested: LotRuleVersion(2),
        };
        assert!(!mismatched.is_invariant_violation());
        assert!(!ProjectionError::SnapshotFingerprintMismatch.is_invariant_violation());
        assert!(
            ProjectionError::Invariant(InvariantViolation::LotsDoNotMatchPosition {
                key: crate::projection::lots::LotKey {
                    account: AccountId::new_random(),
                    instrument: InstrumentId::new_random(),
                },
                lots: "1".into(),
                position: "2".into(),
            })
            .is_invariant_violation()
        );
    }

    #[test]
    fn advancing_a_snapshot_equals_a_full_recompute() {
        // The incremental path must match the reference path: a snapshot is
        // an optimization, not a different model (§3.1).
        let account = AccountId::new_random();
        let contour = contour_of(account);
        let rules = RuleRegistry::with_defaults();
        let ctx = ProjectionContext {
            contour: &contour,
            rules: &rules,
            lot_rule: LotRuleVersion(1),
            instrument_kinds: &std::collections::BTreeMap::new(),
        };
        let events = deposits(account);

        let full = project(&events, &ctx).unwrap();
        let head = project(&events[..2], &ctx).unwrap();
        // The full slice is passed in: the core decides what has already been folded.
        let advanced = advance(head.snapshot(), &events, &ctx).unwrap();

        assert_eq!(
            full.snapshot().fingerprint(),
            advanced.snapshot().fingerprint()
        );
        assert_eq!(full.snapshot().through(), advanced.snapshot().through());
        assert_eq!(
            full.snapshot().prefix_digest(),
            advanced.snapshot().prefix_digest()
        );
    }

    #[test]
    fn import_order_does_not_change_the_projection() {
        // Property §15.3: the projection depends on EffectiveOrder, not on
        // the order in which the files were loaded.
        let account = AccountId::new_random();
        let contour = contour_of(account);
        let rules = RuleRegistry::with_defaults();
        let ctx = ProjectionContext {
            contour: &contour,
            rules: &rules,
            lot_rule: LotRuleVersion(1),
            instrument_kinds: &std::collections::BTreeMap::new(),
        };
        let events = deposits(account);
        let mut shuffled = events.clone();
        shuffled.reverse();

        assert_eq!(
            project(&events, &ctx).unwrap().snapshot().fingerprint(),
            project(&shuffled, &ctx).unwrap().snapshot().fingerprint()
        );
    }

    #[test]
    fn a_tampered_snapshot_is_rejected() {
        // The wrapper stores the snapshot; the core is not required to trust it.
        let account = AccountId::new_random();
        let contour = contour_of(account);
        let rules = RuleRegistry::with_defaults();
        let ctx = ProjectionContext {
            contour: &contour,
            rules: &rules,
            lot_rule: LotRuleVersion(1),
            instrument_kinds: &std::collections::BTreeMap::new(),
        };
        let events = deposits(account);
        let snapshot = project(&events, &ctx).unwrap().into_snapshot();

        // The wrapper assembled the snapshot from parts and substituted an unrelated state,
        // while retaining the old fingerprint.
        let other = project(&events[..2], &ctx).unwrap().into_snapshot();
        let mut parts = snapshot.into_parts();
        parts.state = other.into_parts().state;
        let tampered = Snapshot::restore(parts);

        assert!(matches!(
            advance(&tampered, &events, &ctx),
            Err(ProjectionError::SnapshotFingerprintMismatch)
        ));
    }

    #[test]
    fn an_event_inserted_before_the_snapshot_boundary_forces_a_full_recompute() {
        // The most dangerous case: an event arrived retroactively and was inserted
        // BEFORE the snapshot boundary. It changes neither the boundary nor the state
        // of the snapshot, so a naive “take everything after the boundary” would silently
        // miss it—and produce plausible but incorrect
        // balances. The core must detect this.
        let account = AccountId::new_random();
        let contour = contour_of(account);
        let rules = RuleRegistry::with_defaults();
        let ctx = ProjectionContext {
            contour: &contour,
            rules: &rules,
            lot_rule: LotRuleVersion(1),
            instrument_kinds: &std::collections::BTreeMap::new(),
        };
        let events = deposits(account);
        let snapshot = project(&events, &ctx).unwrap().into_snapshot();

        // A forgotten deposit dated in the middle of the already folded period.
        let forgotten = event_with(
            account,
            date!(2025 - 01 - 02),
            99,
            EventKind::CashIn { amount: rub(777) },
            vec![Leg::cash(account, rub(777))],
        );
        let mut with_backdated = events.clone();
        with_backdated.push(forgotten);

        let error = advance(&snapshot, &with_backdated, &ctx).unwrap_err();
        assert!(
            matches!(error, ProjectionError::PrefixChanged { .. }),
            "expected PrefixChanged, got {error}"
        );

        // A full recomputation sees the forgotten event.
        let recomputed = project(&with_backdated, &ctx).unwrap();
        assert_eq!(
            recomputed
                .state()
                .balances()
                .cash(account, CurrencyCode::Rub),
            Some(rub(10_000 + 20_000 + 30_000 + 40_000 + 777))
        );
    }

    #[test]
    fn reversing_an_event_inside_the_snapshot_forces_a_full_recompute() {
        // A reversal removes an event from the active set, which means it
        // changes the already folded prefix. It cannot be subtracted from the aggregate,
        // and pretending otherwise means silently losing the correction.
        let account = AccountId::new_random();
        let contour = contour_of(account);
        let rules = RuleRegistry::with_defaults();
        let ctx = ProjectionContext {
            contour: &contour,
            rules: &rules,
            lot_rule: LotRuleVersion(1),
            instrument_kinds: &std::collections::BTreeMap::new(),
        };
        let events = deposits(account);
        let snapshot = project(&events[..2], &ctx).unwrap().into_snapshot();

        let mut with_reversal = events.clone();
        with_reversal[3].relation = Relation::Reversal {
            target: events[0].id,
        };

        assert!(matches!(
            advance(&snapshot, &with_reversal, &ctx),
            Err(ProjectionError::PrefixChanged { .. })
        ));
    }

    #[test]
    fn advance_rejects_snapshot_when_missing_accrued_trade_changes_bond_classification() {
        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let other = InstrumentId::new_random();
        let contour = contour_of(account);
        let rules = RuleRegistry::with_defaults();
        let trade = event_with(
            account,
            date!(2026 - 03 - 10),
            1,
            EventKind::Trade {
                side: TradeSide::Buy,
                instrument,
                quantity: Quantity(Dec::one()),
                gross: Money::new(PostedMinor::new(10_000), CurrencyCode::Rub),
                fee: None,
                basis_fee: None,
                basis_fee_exact: None,
                accrued_interest: None,
            },
            vec![
                Leg::cash(
                    account,
                    Money::new(PostedMinor::new(-10_000), CurrencyCode::Rub),
                ),
                Leg {
                    kind: crate::event::leg::LegKind::SecurityQuantity,
                    account,
                    custody: None,
                    instrument: Some(instrument),
                    money: None,
                    quantity: Some(Quantity(Dec::one())),
                },
            ],
        );
        let events = [trade];
        let empty = std::collections::BTreeMap::new();
        let snapshot = project(
            &events,
            &ProjectionContext {
                contour: &contour,
                rules: &rules,
                lot_rule: LotRuleVersion(1),
                instrument_kinds: &empty,
            },
        )
        .unwrap()
        .into_snapshot();

        // Classifying an unrelated instrument does not invalidate the prefix.
        let unrelated = std::collections::BTreeMap::from([(other, InstrumentKind::Share)]);
        assert!(
            advance(
                &snapshot,
                &events,
                &ProjectionContext {
                    contour: &contour,
                    rules: &rules,
                    lot_rule: LotRuleVersion(1),
                    instrument_kinds: &unrelated,
                }
            )
            .is_ok()
        );

        // Classifying the trade's own instrument as a bond invalidates the prefix.
        let bond_kinds = std::collections::BTreeMap::from([(instrument, InstrumentKind::Bond)]);
        assert!(matches!(
            advance(
                &snapshot,
                &events,
                &ProjectionContext {
                    contour: &contour,
                    rules: &rules,
                    lot_rule: LotRuleVersion(1),
                    instrument_kinds: &bond_kinds,
                }
            ),
            Err(ProjectionError::PrefixChanged { .. })
        ));

        // And changing a bond snapshot back to share/untyped invalidates it too.
        let bond_snapshot = project(
            &events,
            &ProjectionContext {
                contour: &contour,
                rules: &rules,
                lot_rule: LotRuleVersion(1),
                instrument_kinds: &bond_kinds,
            },
        )
        .unwrap()
        .into_snapshot();
        let share_kinds = std::collections::BTreeMap::from([(instrument, InstrumentKind::Share)]);
        assert!(matches!(
            advance(
                &bond_snapshot,
                &events,
                &ProjectionContext {
                    contour: &contour,
                    rules: &rules,
                    lot_rule: LotRuleVersion(1),
                    instrument_kinds: &share_kinds,
                }
            ),
            Err(ProjectionError::PrefixChanged { .. })
        ));
    }

    #[test]
    fn a_snapshot_of_another_contour_is_rejected() {
        let account = AccountId::new_random();
        let rules = RuleRegistry::with_defaults();
        let first = contour_of(account);
        let second = contour_of(account);
        let events = deposits(account);
        let snapshot = project(
            &events,
            &ProjectionContext {
                contour: &first,
                rules: &rules,
                lot_rule: LotRuleVersion(1),
                instrument_kinds: &std::collections::BTreeMap::new(),
            },
        )
        .unwrap()
        .into_snapshot();

        assert!(matches!(
            advance(
                &snapshot,
                &events,
                &ProjectionContext {
                    contour: &second,
                    rules: &rules,
                    lot_rule: LotRuleVersion(1),
                    instrument_kinds: &std::collections::BTreeMap::new(),
                }
            ),
            Err(ProjectionError::SnapshotContourMismatch { .. })
        ));
    }

    #[test]
    fn a_leg_contradicting_the_event_never_reaches_the_projection() {
        // An event whose leg contradicts its event type is rejected
        // by the input gate—before it enters the append-only log.
        // The invariant “the sum of lots equals the position” remains the second line of defense:
        // it catches the same mismatch if it comes from storage
        // populated by bypassing ingestion (§15.2).
        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let contour = contour_of(account);
        let rules = RuleRegistry::with_defaults();
        let ctx = ProjectionContext {
            contour: &contour,
            rules: &rules,
            lot_rule: LotRuleVersion(1),
            instrument_kinds: &std::collections::BTreeMap::new(),
        };
        let event = event_with(
            account,
            date!(2025 - 04 - 01),
            1,
            EventKind::Trade {
                side: crate::event::kind::TradeSide::Buy,
                instrument,
                quantity: qty(100),
                gross: rub(1_000_000),
                fee: None,
                accrued_interest: None,
                basis_fee: None,
                basis_fee_exact: None,
            },
            vec![
                Leg::cash(account, rub(-1_000_000)),
                // The leg says 90 securities, while the event type says 100.
                Leg::security(account, CustodyId::new_random(), instrument, qty(90)),
            ],
        );

        // The event-shape gate rejects the contradiction on its own.
        assert!(matches!(
            event.validate_structure(),
            Err(crate::event::EventValidationError::LegDoesNotMatchEvent { .. })
        ));

        // Nor is a projection built from such an event: it rechecks the shape
        // because it is not required to trust what is stored.
        let error = project(&[event], &ctx).unwrap_err();
        assert!(error.is_invariant_violation(), "{error}");
        assert_eq!(error.code(), "invariant");
    }
    #[test]
    fn partial_returns_excludes_only_the_failed_account_and_instrument_pair() {
        use lots::{LotKey, PositionFailure, UnprojectedPosition};

        let account = AccountId::new_random();
        let other = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let day = date!(2025 - 04 - 01);
        let contour =
            ContourDefinition::new(ContourId::new_random(), ContourVersion(1), [account, other]);
        let rules = RuleRegistry::with_defaults();
        let context = ProjectionContext {
            contour: &contour,
            rules: &rules,
            lot_rule: LotRuleVersion(1),
            instrument_kinds: &std::collections::BTreeMap::new(),
        };
        let trade = |account, sequence, signed_units: i64, cash_minor| {
            event_with(
                account,
                day,
                sequence,
                EventKind::Trade {
                    side: if signed_units > 0 {
                        TradeSide::Buy
                    } else {
                        TradeSide::Sell
                    },
                    instrument,
                    quantity: qty(signed_units.abs()),
                    gross: rub(i64::abs(cash_minor)),
                    fee: None,
                    accrued_interest: None,
                    basis_fee: None,
                    basis_fee_exact: None,
                },
                vec![
                    Leg::cash(account, rub(cash_minor)),
                    Leg::security_without_custody(account, instrument, qty(signed_units)),
                ],
            )
        };
        let events = [
            trade(account, 1, 3, -300),
            trade(other, 2, 4, -400),
            trade(account, 3, -5, 500),
            trade(account, 4, 2, -200),
        ];
        assert!(matches!(
            project(&events, &context),
            Err(ProjectionError::Lot(LotError::InsufficientQuantity { .. }))
        ));
        let result = project_for_returns(&events, &context).unwrap();
        let key = LotKey {
            account,
            instrument,
        };
        assert_eq!(
            result.book().unprojected().copied().collect::<Vec<_>>(),
            vec![UnprojectedPosition {
                key,
                event: events[2].id,
                reason: PositionFailure::InsufficientQuantity {
                    requested: qty(5),
                    available: qty(3)
                },
            }]
        );
        assert!(result.book().entry(&key).is_none());
        let other_key = LotKey {
            account: other,
            instrument,
        };
        assert_eq!(
            result.book().entry(&other_key).unwrap().quantity().unwrap(),
            qty(4)
        );

        let unknown_rule = ProjectionContext {
            lot_rule: LotRuleVersion(u32::MAX),
            ..context
        };
        assert!(matches!(
            project_for_returns(&events, &unknown_rule),
            Err(ProjectionError::Lot(LotError::UnknownRule { .. }))
        ));
    }

    #[test]
    fn partial_returns_checks_trade_basis_after_a_position_fails() {
        use crate::money::{CalcMoney, MoneyError};

        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let day = date!(2025 - 04 - 01);
        let contour = contour_of(account);
        let rules = RuleRegistry::with_defaults();
        let context = ProjectionContext {
            contour: &contour,
            rules: &rules,
            lot_rule: LotRuleVersion(1),
            instrument_kinds: &std::collections::BTreeMap::new(),
        };
        let sale = event_with(
            account,
            day,
            1,
            EventKind::Trade {
                side: TradeSide::Sell,
                instrument,
                quantity: qty(1),
                gross: rub(100),
                fee: None,
                accrued_interest: None,
                basis_fee: None,
                basis_fee_exact: None,
            },
            vec![
                Leg::cash(account, rub(100)),
                Leg::security_without_custody(account, instrument, qty(-1)),
            ],
        );
        let purchase = event_with(
            account,
            day,
            2,
            EventKind::Trade {
                side: TradeSide::Buy,
                instrument,
                quantity: qty(2),
                gross: rub(i64::MAX),
                fee: None,
                accrued_interest: None,
                basis_fee: Some(rub(1)),
                basis_fee_exact: Some(CalcMoney::new(
                    Dec::new(Decimal::new(1, 2)),
                    CurrencyCode::Rub,
                )),
            },
            vec![
                Leg::cash(account, rub(-i64::MAX)),
                Leg::security_without_custody(account, instrument, qty(2)),
            ],
        );
        assert!(purchase.validate_structure().is_ok());
        assert!(matches!(
            project(std::slice::from_ref(&sale), &context),
            Err(ProjectionError::Lot(LotError::MissingPosition { .. }))
        ));
        assert_eq!(
            project_for_returns(&[sale, purchase], &context),
            Err(ProjectionError::Lot(LotError::Money(MoneyError::Overflow)))
        );
    }

    #[test]
    fn partial_returns_names_the_missing_position_for_an_outgoing_transfer() {
        use lots::{LotKey, PositionFailure, UnprojectedPosition};

        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let contour = contour_of(account);
        let rules = RuleRegistry::with_defaults();
        let context = ProjectionContext {
            contour: &contour,
            rules: &rules,
            lot_rule: LotRuleVersion(1),
            instrument_kinds: &std::collections::BTreeMap::new(),
        };
        let transfer = event_with(
            account,
            date!(2025 - 04 - 01),
            1,
            EventKind::SecuritiesTransferOut {
                instrument,
                quantity: qty(2),
            },
            vec![Leg::security_without_custody(account, instrument, qty(-2))],
        );
        let event = transfer.id;
        let projection = project_for_returns(&[transfer], &context).unwrap();
        let failure = projection.book().unprojected().next().unwrap();
        assert_eq!(
            *failure,
            UnprojectedPosition {
                key: LotKey {
                    account,
                    instrument,
                },
                event,
                reason: PositionFailure::MissingPosition { requested: qty(2) },
            }
        );
        assert_eq!(failure.reason.code(), "missing_position");
        assert_eq!(failure.reason.quantities(), Some((qty(2), qty(0))));
    }

    #[test]
    fn mixed_day_projection_is_reproducible() {
        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let custody = CustodyId::new_random();
        let day = date!(2026 - 03 - 01);
        let contour = contour_of(account);
        let rules = RuleRegistry::with_defaults();
        let ctx = ProjectionContext {
            contour: &contour,
            rules: &rules,
            lot_rule: LotRuleVersion(1),
            instrument_kinds: &std::collections::BTreeMap::new(),
        };

        let mut buy = event_with(
            account,
            day,
            1,
            EventKind::Trade {
                side: TradeSide::Buy,
                instrument,
                quantity: qty(1),
                gross: rub(100),
                fee: None,
                accrued_interest: None,
                basis_fee: None,
                basis_fee_exact: None,
            },
            vec![
                Leg::cash(account, rub(-100)),
                Leg::security(account, custody, instrument, qty(1)),
            ],
        );
        buy.order = EffectiveOrder::with_source_time(day, time!(09:00:00), 1);

        let mut sell = event_with(
            account,
            day,
            2,
            EventKind::Trade {
                side: TradeSide::Sell,
                instrument,
                quantity: qty(1),
                gross: rub(120),
                fee: None,
                accrued_interest: None,
                basis_fee: None,
                basis_fee_exact: None,
            },
            vec![
                Leg::cash(account, rub(120)),
                Leg::security(account, custody, instrument, qty(-1)),
            ],
        );
        sell.order = EffectiveOrder::with_source_time(day, time!(10:00:00), 2);

        let mut coupon = event_with(
            account,
            day,
            3,
            EventKind::Income {
                instrument: Some(instrument),
                gross: rub(10),
                kind: Some(IncomeKind::Coupon),
            },
            vec![Leg::cash(account, rub(10))],
        );
        coupon.order = EffectiveOrder::new(day, 3);

        let events = vec![buy, sell, coupon];
        let mut reversed = events.clone();
        reversed.reverse();
        assert_eq!(
            project(&events, &ctx).unwrap().snapshot().fingerprint(),
            project(&reversed, &ctx).unwrap().snapshot().fingerprint()
        );
    }
    fn split_event(account: AccountId, instrument: InstrumentId, before: u32, after: u32) -> Event {
        event_with(
            account,
            date!(2025 - 03 - 27),
            40,
            EventKind::CorporateAction {
                action: CorporateAction::Split {
                    instrument,
                    effective_date: date!(2025 - 03 - 27),
                    ratio: SplitRatio::new(before, after).unwrap(),
                    identity: None,
                },
            },
            vec![],
        )
    }

    #[test]
    fn refusal_marker_blocks_only_the_named_pair_from_its_exchange_day() {
        use crate::event::source_row::{RefusedRow, RowName, SourceRowKey, SplitRefusal};
        use crate::reconciliation::{Dimension, claim::AssertionPeriod};
        use time::macros::datetime;

        let account = AccountId::new_random();
        let affected = PositionKey {
            account,
            instrument: InstrumentId::new_random(),
        };
        let unrelated = PositionKey {
            account,
            instrument: InstrumentId::new_random(),
        };
        let contour = contour_of(account);
        let rules = RuleRegistry::with_defaults();
        let ctx = ProjectionContext {
            contour: &contour,
            rules: &rules,
            lot_rule: LotRuleVersion(1),
            instrument_kinds: &std::collections::BTreeMap::new(),
        };
        let before = date!(2025 - 03 - 26);
        let effective_date = date!(2025 - 03 - 27);
        let recorded = date!(2025 - 03 - 31);
        let source = crate::event::corporate_action::MOEX_ISS_SPLIT_SOURCE;
        let buy = api_fill(affected, datetime!(2025-03-26 20:59), before, 2);
        let healthy = api_fill(unrelated, datetime!(2025-03-26 20:59), before, 7);
        let trade = api_fill(affected, datetime!(2025-03-26 21:00), effective_date, 5);
        let marker = event_with(
            account,
            recorded,
            44,
            EventKind::ImportCoverageGap {
                period: AssertionPeriod::between(effective_date, recorded).unwrap(),
                dimensions: [Dimension::Positions].into_iter().collect(),
                refused: 1,
                rows: vec![RefusedRow {
                    key: SourceRowKey {
                        source,
                        row: RowName::Given("test-sec:2025-03-27".to_owned()),
                    },
                    dimensions: [Dimension::Positions].into_iter().collect(),
                    split: Some(SplitRefusal {
                        instrument: affected.instrument,
                        effective_date,
                        reason: SplitRefusalReason::Unknown,
                    }),
                }],
            },
            vec![],
        );
        let actions = [
            buy,
            healthy,
            trade,
            marker,
            split_event(account, affected.instrument, 1, 10),
        ];
        let previous = project_through(&actions, &ctx, before).unwrap();
        assert_eq!(
            previous.state().balances().position(&affected),
            Some(qty(2))
        );
        let state = project_through(&actions, &ctx, effective_date).unwrap();
        let state = state.state();
        assert_eq!(state.balances().position(&affected), None);
        assert_eq!(state.balances().position(&unrelated), Some(qty(7)));
        assert_eq!(
            state.balances().cash(account, CurrencyCode::Rub),
            Some(rub(-1400))
        );
        assert_eq!(
            state
                .book()
                .unprojected_position(&lot_key(affected))
                .unwrap()
                .reason,
            PositionFailure::SplitUnitsUnknown {
                source,
                effective_date
            }
        );
    }

    fn api_fill(
        key: PositionKey,
        execution: time::PrimitiveDateTime,
        settlement: Date,
        units: i64,
    ) -> Event {
        use crate::dates::{EventDates, SettledDate, TradeDate};
        use crate::event::provenance::ParserVersion;
        let gross = rub(units.abs() * 100);
        let mut event = event_with(
            key.account,
            settlement,
            2,
            EventKind::Trade {
                side: if units > 0 {
                    TradeSide::Buy
                } else {
                    TradeSide::Sell
                },
                instrument: key.instrument,
                quantity: qty(units.abs()),
                gross,
                fee: None,
                accrued_interest: None,
                basis_fee: None,
                basis_fee_exact: None,
            },
            vec![
                Leg::security_without_custody(key.account, key.instrument, qty(units)),
                Leg::cash(key.account, rub(-units * 100)),
            ],
        );
        event.order = EffectiveOrder::with_source_time(settlement, execution.time(), 2);
        event.dates =
            EventDates::for_trade(TradeDate(execution.date()), Some(SettledDate(settlement)));
        event.provenance = crate::event::provenance::Provenance::new(
            event.provenance.source(),
            event.provenance.raw_hash().clone(),
            ParserVersion("tinkoff-api/14".to_owned()),
        );
        event
    }

    #[test]
    fn a_lot_gap_at_a_split_keeps_the_boundary_refusal_and_blocks_later_quantities() {
        // A sale the lots cannot explain leaves an ordinary lot refusal. At the
        // split that must become a split refusal carrying its own date and
        // source: an untyped failure withholds only the lots, so the balance
        // would be rebuilt from the trade legs and the purchase after it would
        // publish a quantity the split never converted.
        use time::macros::datetime;

        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let key = PositionKey {
            account,
            instrument,
        };
        let contour = contour_of(account);
        let rules = RuleRegistry::with_defaults();
        let ctx = ProjectionContext {
            contour: &contour,
            rules: &rules,
            lot_rule: LotRuleVersion(1),
            instrument_kinds: &std::collections::BTreeMap::new(),
        };
        let unexplained = api_fill(key, datetime!(2025-03-25 10:00), date!(2025 - 03 - 25), -2);
        let buy = api_fill(key, datetime!(2025-03-26 10:00), date!(2025 - 03 - 26), 2);
        let split = split_event(account, instrument, 1, 10);
        let source = split.provenance.source();
        let later = api_fill(key, datetime!(2025-03-28 10:00), date!(2025 - 03 - 28), 3);

        // The returns path is the partial one: a lot the journal cannot
        // explain is recorded, not fatal, and that is exactly where the split
        // must keep its own typed refusal.
        let state = project_for_returns(&[unexplained, buy, split, later], &ctx).unwrap();
        assert_eq!(
            state.balances().position(&key),
            None,
            "a purchase after a refused split must not publish a quantity on its own"
        );
        assert_eq!(
            state
                .book()
                .unprojected_position(&lot_key(key))
                .unwrap()
                .reason,
            PositionFailure::SplitUnitsUnknown {
                source,
                effective_date: date!(2025 - 03 - 27),
            }
        );
    }

    #[test]
    fn a_conversion_from_a_refused_boundary_withholds_the_successor_too() {
        // The successor's units are the predecessor's units in another
        // instrument. When the predecessor's boundary is unproven, the refusal
        // must travel with the conversion: otherwise a later purchase of the
        // successor alone rebuilds a balance that the conversion never
        // established, and the report publishes a holding of three units.
        use crate::event::corporate_action::{BasisTransferRule, FractionalTreatment};
        use crate::event::source_row::{RefusedRow, RowName, SourceRowKey, SplitRefusal};
        use crate::ids::CustodyId;
        use crate::reconciliation::{Dimension, claim::AssertionPeriod};
        use time::macros::datetime;

        let account = AccountId::new_random();
        let predecessor = InstrumentId::new_random();
        let successor = InstrumentId::new_random();
        let custody = CustodyId::new_random();
        let contour = contour_of(account);
        let rules = RuleRegistry::with_defaults();
        let ctx = ProjectionContext {
            contour: &contour,
            rules: &rules,
            lot_rule: LotRuleVersion(1),
            instrument_kinds: &std::collections::BTreeMap::new(),
        };
        let before = date!(2025 - 03 - 26);
        let boundary = date!(2025 - 03 - 27);
        let source = crate::event::corporate_action::MOEX_ISS_SPLIT_SOURCE;
        let purchase = api_fill(
            PositionKey {
                account,
                instrument: predecessor,
            },
            datetime!(2025-03-25 10:00),
            before,
            2,
        );
        let marker = event_with(
            account,
            boundary,
            43,
            EventKind::ImportCoverageGap {
                period: AssertionPeriod::between(boundary, boundary).unwrap(),
                dimensions: [Dimension::Positions].into_iter().collect(),
                refused: 1,
                rows: vec![RefusedRow {
                    key: SourceRowKey {
                        source,
                        row: RowName::Given("test-predecessor:2025-03-27".to_owned()),
                    },
                    dimensions: [Dimension::Positions].into_iter().collect(),
                    split: Some(SplitRefusal {
                        instrument: predecessor,
                        effective_date: boundary,
                        reason: SplitRefusalReason::Unknown,
                    }),
                }],
            },
            vec![],
        );
        let conversion = event_with(
            account,
            boundary,
            44,
            EventKind::CorporateAction {
                action: CorporateAction::Conversion {
                    predecessor,
                    successor,
                    custody,
                    ratio: qty(1).0,
                    quantity_in: qty(2),
                    quantity_out: qty(2),
                    fractional: FractionalTreatment::NotApplicable,
                    compensation: None,
                    effective_date: boundary,
                    record_date: None,
                    grounds: None,
                    basis_transfer: BasisTransferRule::CarryOver,
                },
            },
            vec![
                Leg::security(account, custody, predecessor, qty(-2)),
                Leg::security(account, custody, successor, qty(2)),
            ],
        );
        let later = api_fill(
            PositionKey {
                account,
                instrument: successor,
            },
            datetime!(2025-03-28 10:00),
            date!(2025 - 03 - 28),
            3,
        );
        let state = project_for_returns(&[purchase, marker, conversion, later], &ctx).unwrap();
        assert_eq!(
            state.balances().position(&PositionKey {
                account,
                instrument: successor,
            }),
            None,
            "a purchase after the converted refusal must not publish a quantity"
        );
        assert_eq!(
            state
                .book()
                .unprojected_position(&lot_key(PositionKey {
                    account,
                    instrument: successor,
                }))
                .unwrap()
                .reason
                .split_boundary(),
            Some((source, boundary)),
            "the boundary refusal travels with the conversion"
        );
    }

    #[test]
    fn units_are_compared_rather_than_postings_at_a_boundary() {
        // Account A holds two units before the split and records it, so it holds
        // twenty in the new units. Account B is empty before the boundary and
        // buys three the day after: those three are already in the new units
        // even though B has no split of its own, and hiding them would drop a
        // correct holding. An account that bought before the boundary without
        // recording the split is the opposite case and stays unproven.
        use time::macros::datetime;

        let held = InstrumentId::new_random();
        let before = AccountId::new_random();
        let after = AccountId::new_random();
        let crossed = AccountId::new_random();
        let contour = crate::contour::ContourDefinition::new(
            ContourId(uuid::Uuid::from_u128(3)),
            ContourVersion(1),
            [before, after, crossed],
        );
        let rules = RuleRegistry::with_defaults();
        let ctx = ProjectionContext {
            contour: &contour,
            rules: &rules,
            lot_rule: LotRuleVersion(1),
            instrument_kinds: &std::collections::BTreeMap::new(),
        };
        let key = |account| PositionKey {
            account,
            instrument: held,
        };
        let events = [
            api_fill(
                key(before),
                datetime!(2025-03-26 10:00),
                date!(2025 - 03 - 26),
                2,
            ),
            api_fill(
                key(after),
                datetime!(2025 - 03 - 28 10:00),
                date!(2025 - 03 - 28),
                3,
            ),
            api_fill(
                key(crossed),
                datetime!(2025-03-26 10:00),
                date!(2025 - 03 - 26),
                3,
            ),
            split_event(before, held, 1, 10),
        ];
        let projected = project(&events, &ctx).unwrap();
        let balances = projected.state().balances();
        assert_eq!(balances.position(&key(before)), Some(qty(20)));
        assert!(balances.position_has_current_units(&key(before)));
        assert_eq!(balances.position(&key(after)), Some(qty(3)));
        assert!(
            balances.position_has_current_units(&key(after)),
            "a purchase after the boundary is already in the new units"
        );
        assert_eq!(balances.position(&key(crossed)), Some(qty(3)));
        assert!(
            !balances.position_has_current_units(&key(crossed)),
            "a holding that crossed the boundary unrecorded is not proven"
        );
    }

    #[test]
    fn moscow_boundary_selects_units_separately_from_settlement_and_replays_fifo() {
        use time::macros::datetime;
        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let key = PositionKey {
            account,
            instrument,
        };
        let contour = contour_of(account);
        let rules = RuleRegistry::with_defaults();
        let ctx = ProjectionContext {
            contour: &contour,
            rules: &rules,
            lot_rule: LotRuleVersion(1),
            instrument_kinds: &std::collections::BTreeMap::new(),
        };
        let early = api_fill(key, datetime!(2025-03-26 19:59), date!(2025 - 03 - 28), 1);
        let early_id = early.id;
        let next = api_fill(key, datetime!(2025-03-26 20:59), date!(2025 - 03 - 28), 2);
        let next_id = next.id;
        let sale = api_fill(key, datetime!(2025-03-26 21:00), date!(2025 - 03 - 31), -5);
        let late = api_fill(key, datetime!(2025-03-27 09:00), date!(2025 - 03 - 31), 1);
        let late_id = late.id;
        let split = split_event(account, instrument, 1, 10);
        let pre = project_through(
            &[early.clone(), next.clone(), sale.clone()],
            &ctx,
            date!(2025 - 03 - 26),
        )
        .unwrap();
        assert_eq!(pre.state().balances().position(&key), Some(qty(3)));
        assert_eq!(
            pre.state().balances().cash(account, CurrencyCode::Rub),
            None
        );
        let events = [sale, late, next, early, split];
        let full = project_through(&events, &ctx, date!(2025 - 03 - 27)).unwrap();
        assert_eq!(full.state().balances().position(&key), Some(qty(26)));
        assert_eq!(
            full.state().balances().cash(account, CurrencyCode::Rub),
            None
        );
        assert!(full.state().flows().external().is_empty());
        let lots = full.state().book().entry(&lot_key(key)).unwrap().lots();
        assert_eq!(
            lots.iter().map(|lot| lot.id.0).collect::<Vec<_>>(),
            [early_id.inner(), next_id.inner(), late_id.inner()]
        );
        assert_eq!(
            lots.iter()
                .map(|lot| (lot.quantity, lot.cost_basis))
                .collect::<Vec<_>>(),
            [(qty(5), rub(50)), (qty(20), rub(200)), (qty(1), rub(100)),]
        );
        let warmed = advance(pre.snapshot(), &events, &ctx).unwrap();
        assert_eq!(
            warmed.state().balances().cash(account, CurrencyCode::Rub),
            Some(rub(100))
        );
        assert_eq!(
            warmed.state().fingerprint(),
            project(&events, &ctx).unwrap().state().fingerprint()
        );
    }

    #[test]
    fn reverse_split_checks_each_lot_and_preserves_representable_fractions() {
        use time::macros::datetime;
        let account = AccountId::new_random();
        let other = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let key = PositionKey {
            account,
            instrument,
        };
        let other_key = PositionKey {
            account: other,
            instrument,
        };
        let contour =
            ContourDefinition::new(ContourId::new_random(), ContourVersion(1), [account, other]);
        let rules = RuleRegistry::with_defaults();
        let ctx = ProjectionContext {
            contour: &contour,
            rules: &rules,
            lot_rule: LotRuleVersion(1),
            instrument_kinds: &std::collections::BTreeMap::new(),
        };
        let buy = |key, units| {
            api_fill(
                key,
                datetime!(2025-03-25 12:00),
                date!(2025 - 03 - 26),
                units,
            )
        };
        let unrelated = buy(other_key, 3);
        let valid = project(
            &[
                buy(key, 2500),
                buy(key, 2500),
                split_event(account, instrument, 5000, 1),
            ],
            &ctx,
        )
        .unwrap();
        assert_eq!(valid.state().balances().position(&key), Some(qty(1)));
        let entry = valid.state().book().entry(&lot_key(key)).unwrap();
        assert_eq!(
            entry
                .lots()
                .iter()
                .map(|lot| lot.quantity)
                .collect::<Vec<_>>(),
            [Quantity(Dec::new(Decimal::new(5, 1))); 2]
        );
        assert_eq!(entry.remaining_basis().unwrap(), Some(rub(500_000)));
        let fractional = project(
            &[buy(key, 5001), split_event(account, instrument, 5000, 1)],
            &ctx,
        )
        .unwrap();
        assert_eq!(
            fractional.state().balances().position(&key),
            Some(Quantity(Dec::new(Decimal::new(10002, 4))))
        );

        let split = split_event(account, instrument, 3, 1);
        let initially_valid = project(&[buy(key, 3), split.clone()], &ctx).unwrap();
        assert_eq!(
            initially_valid.state().balances().position(&key),
            Some(qty(1))
        );
        let backfilled = advance(
            initially_valid.snapshot(),
            &[buy(key, 3), split.clone(), buy(key, 1)],
            &ctx,
        )
        .unwrap();
        assert!(matches!(
            backfilled
                .state()
                .book()
                .unprojected()
                .next()
                .unwrap()
                .reason,
            PositionFailure::SplitQuantityNotRepresentable { .. }
        ));
        let indivisible = project(&[buy(key, 1), buy(key, 2), split, unrelated], &ctx).unwrap();
        assert_eq!(indivisible.state().balances().position(&key), None);
        assert_eq!(
            indivisible.state().balances().position(&other_key),
            Some(qty(3))
        );
        assert_eq!(
            indivisible
                .state()
                .balances()
                .cash(account, CurrencyCode::Rub),
            Some(rub(-300))
        );
        assert!(matches!(
            indivisible
                .state()
                .book()
                .unprojected()
                .next()
                .unwrap()
                .reason,
            PositionFailure::SplitLotNotRepresentable { .. }
        ));
    }

    #[test]
    fn an_old_event_without_source_time_still_projects() {
        let account = AccountId::new_random();
        let contour = contour_of(account);
        let rules = RuleRegistry::with_defaults();
        let ctx = ProjectionContext {
            contour: &contour,
            rules: &rules,
            lot_rule: LotRuleVersion(1),
            instrument_kinds: &std::collections::BTreeMap::new(),
        };
        let event = deposits(account).remove(0);
        let mut value = serde_json::to_value(&event).unwrap();
        value
            .get_mut("order")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("source_time");
        let restored = serde_json::from_value(value).unwrap();

        let projection = project(&[restored], &ctx).unwrap();
        assert_eq!(
            projection
                .state()
                .balances()
                .cash(account, CurrencyCode::Rub),
            Some(rub(10_000))
        );
    }
}
