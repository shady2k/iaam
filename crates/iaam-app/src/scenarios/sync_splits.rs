//! Read MOEX's public register and plan a bound account's journal batch.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use iaam_core::contour::{ContourDefinition, ContourId, ContourVersion};
use iaam_core::dates::{EffectiveOrder, EventDates, TradeDate};
use iaam_core::event::corporate_action::{
    CorporateAction, MOEX_ISS_SPLIT_SOURCE, MOEX_SPLIT_NOTICES, SplitIdentity,
};
use iaam_core::event::kind::EventKind;
use iaam_core::event::quantity;
use iaam_core::event::source_row::{SplitRefusal as BoundaryRefusal, SplitRefusalReason};
use iaam_core::instrument::{AliasInterval, AliasNamespace};
use iaam_core::money::Quantity;
use iaam_core::projection::lots::PositionFailure;
use iaam_core::projection::{ProjectionContext, QuantityFold, balances::PositionKey, lots::LotKey};
use iaam_core::rules::{LotRuleVersion, RuleRegistry};
use iaam_market::moex::{StockSplit, parse_splits, splits_request};

use crate::ports::{AliasUpsert, InstrumentView};

use super::*;

const PARSER: &str = "moex-iss-splits/1";

pub(super) fn source_channel() -> SourceChannel {
    SourceChannel {
        source: MOEX_ISS_SPLIT_SOURCE,
        parser_version: ParserVersion(PARSER.to_owned()),
        document: None,
    }
}

pub(super) async fn read_register(
    services: &AppServices,
    context: BrokerRequestContext<'_>,
) -> Result<Vec<StockSplit>, String> {
    let request = splits_request().with_request_allowance(context.allowance.clone());
    let read = services.http.send(request);
    let response = if let Some(deadline) = context.deadline {
        tokio::time::timeout_at(deadline.into(), read)
            .await
            .map_err(|_| "MOEX ISS split register missed the broker sync deadline".to_owned())?
    } else {
        read.await
    }
    .map_err(|error| error.to_string())?;
    if !(200..300).contains(&response.status) {
        return Err(format!(
            "MOEX ISS split register returned HTTP {}",
            response.status
        ));
    }
    let body = std::str::from_utf8(&response.body).map_err(|error| error.to_string())?;
    parse_splits(body, iaam_market::ObservedAt(OffsetDateTime::now_utc()))
        .map_err(|error| error.to_string())
}

pub(super) struct Batch {
    pub owner: OwnerId,
    pub account: AccountId,
    /// What presented the sync: a token, or the daily queue that names none.
    pub origin: SyncOrigin,
    pub broker: BrokerCode,
    pub number: String,
    pub discovered: bool,
    pub scope: dedup::IdentityScope,
    /// First day this attempt re-read. A recorded gap is only unproven evidence
    /// where it reaches before it: inside the window this attempt's own
    /// coverage speaks for the interval.
    pub from: Date,
    pub through: Date,
    /// The first day of the sync window whose positions this attempt could not
    /// take whole, when it refused a position row.
    ///
    /// The planner scales whatever balance its fold holds, and the fold can
    /// only know what reached the journal. A sale refused in this very sync is
    /// absent from it, so a split planned from the fold would multiply a
    /// remaining quantity the account no longer had. The gap is dated: a split
    /// on a day the refusal does not reach yet is unaffected.
    pub position_gap_from: Option<Date>,
    pub register: Option<Result<Vec<StockSplit>, String>>,
    pub instruments: Vec<InstrumentView>,
    pub movements: Vec<Event>,
}

pub(super) struct SplitRefusal {
    pub row: String,
    pub date: Date,
    pub reason: String,
    pub raw: String,
    pub(crate) position: Option<BoundaryRefusal>,
}

impl SplitRefusal {
    fn from_row(row: &StockSplit, reason: impl Into<String>) -> Self {
        Self {
            row: format!("{}:{}", row.secid(), row.trade_date()),
            date: row.trade_date(),
            reason: reason.into(),
            raw: row.raw_row().to_owned(),
            position: None,
        }
    }
}

pub(super) type MovementVerdict = Result<Recorded, String>;

pub(super) struct BatchResult {
    pub binding_recorded: bool,
    pub position_confirmation_blocked: bool,
    pub movements: HashMap<EventId, MovementVerdict>,
    pub splits: Vec<Recorded>,
    /// Every event the batch sent to the journal with what became of it, in
    /// append order, so the sync's own reading of the journal stays current.
    pub appended: Vec<(Event, Recorded)>,
    pub refusals: Vec<SplitRefusal>,
}

struct Candidate<'a> {
    row: &'a StockSplit,
    event: Event,
    alias: Option<AliasUpsert>,
    refusal: Option<&'static str>,
}

type AliasIndex<'a> = BTreeMap<(AliasNamespace, &'a str), Vec<&'a AliasUpsert>>;
type Slot = (InstrumentId, Date);
type RefusalKey = (String, InstrumentId, Date);

fn gap_marker(event: &Event) -> Option<RefusalKey> {
    let EventKind::ImportCoverageGap { rows, .. } = &event.kind else {
        return None;
    };
    let [row] = rows.as_slice() else {
        return None;
    };
    let split = row.split?;
    let RowName::Given(name) = &row.key.row else {
        return None;
    };
    Some((name.clone(), split.instrument, split.effective_date))
}

fn key_for(row: &StockSplit, instrument: InstrumentId) -> RefusalKey {
    (
        format!("{}:{}", row.secid(), row.trade_date()),
        instrument,
        row.trade_date(),
    )
}

fn gap_event(
    batch: &Batch,
    row: &StockSplit,
    split: BoundaryRefusal,
    previous: Option<EventId>,
) -> Event {
    let (row_key, instrument, day) = key_for(row, split.instrument);
    let idempotency = format!(
        "moex-split-refused/{}/{}/{row_key}/{:?}/{previous:?}",
        batch.account.inner(),
        instrument.inner(),
        split.reason
    );
    let provenance = batch.origin.declare(Provenance::new(
        MOEX_ISS_SPLIT_SOURCE,
        raw_hash(row.raw_row()),
        ParserVersion(PARSER.to_owned()),
    ));
    coverage_gap::gap_event(
        coverage_gap::GapTarget {
            owner: batch.owner,
            account: batch.account,
            period: iaam_core::reconciliation::claim::AssertionPeriod {
                from: day,
                to: batch.through,
            },
        },
        vec![RefusedRow {
            key: SourceRowKey {
                source: MOEX_ISS_SPLIT_SOURCE,
                row: RowName::Given(row_key),
            },
            dimensions: [Dimension::Positions, Dimension::TaxBasis]
                .into_iter()
                .collect(),
            split: Some(split),
        }],
        provenance,
        idempotency,
    )
    .expect("a split refusal taints positions")
}

fn raw_hash(raw: &str) -> RawHash {
    let digest = Sha256::digest(raw.as_bytes());
    let hex = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    RawHash::parse(&hex).expect("SHA-256 is a valid raw hash")
}

fn resolve_gap(event: &Event, origin: SyncOrigin) -> Event {
    let key = format!("moex-split-refused/resolved/{}", event.id.inner());
    Event {
        id: EventId::new_random(),
        idempotency_key: Some(key.clone()),
        relation: Relation::Reversal { target: event.id },
        provenance: origin.declare(Provenance::new(
            MOEX_ISS_SPLIT_SOURCE,
            raw_hash(&key),
            ParserVersion(PARSER.to_owned()),
        )),
        ..event.clone()
    }
}

fn at<'a>(
    index: &AliasIndex<'a>,
    ns: AliasNamespace,
    value: &str,
    day: Date,
) -> Vec<&'a AliasUpsert> {
    index
        .get(&(ns, value))
        .into_iter()
        .flatten()
        .copied()
        .filter(|alias| alias.interval.covers(day))
        .collect()
}

fn unique_target(aliases: &[&AliasUpsert]) -> Option<InstrumentId> {
    let first = aliases.first()?.instrument;
    aliases
        .iter()
        .all(|alias| alias.instrument == first)
        .then_some(first)
}

fn proof(
    row: &StockSplit,
    index: &AliasIndex<'_>,
    isins_by_instrument: &BTreeMap<InstrumentId, Vec<&AliasUpsert>>,
) -> Result<(InstrumentId, SplitIdentity, Option<AliasUpsert>), &'static str> {
    const CONFLICT: &str = "ambiguous/conflicting alias or ISIN";
    const MISSING: &str = "missing dated proof";
    let day = row.trade_date();
    let code = row.secid().as_str();
    let secid = at(index, AliasNamespace::MoexSecid, code, day);
    let dated = MOEX_SPLIT_NOTICES
        .iter()
        .find(|(secid, date, _, _)| *secid == code && *date == day);
    let following = day.next_day().ok_or(MISSING)?;
    let (instrument, isin, reference) = if let Some((_, _, isin, reference)) = dated {
        let joined = at(index, AliasNamespace::Isin, isin, day);
        let instrument =
            unique_target(&joined).ok_or(if joined.is_empty() { MISSING } else { CONFLICT })?;
        if secid.iter().any(|alias| alias.instrument != instrument) {
            return Err(CONFLICT);
        }
        (instrument, (*isin).to_owned(), (*reference).to_owned())
    } else {
        let instrument =
            unique_target(&secid).ok_or(if secid.is_empty() { MISSING } else { CONFLICT })?;
        if !secid.iter().any(|alias| {
            alias.source == MOEX_ISS_SPLIT_SOURCE
                && alias.interval.valid_from == day
                && alias.interval.valid_to == Some(following)
        }) {
            return Err(MISSING);
        }
        let mut isins = isins_by_instrument
            .get(&instrument)
            .into_iter()
            .flatten()
            .copied()
            .filter(|alias| alias.interval.covers(day))
            .map(|alias| alias.value.as_str());
        let isin = isins.next().ok_or(MISSING)?;
        if isins.any(|other| other != isin)
            || unique_target(&at(index, AliasNamespace::Isin, isin, day)) != Some(instrument)
        {
            return Err(CONFLICT);
        }
        (
            instrument,
            isin.to_owned(),
            SplitIdentity::catalogue_reference(code, day),
        )
    };
    if isins_by_instrument
        .get(&instrument)
        .into_iter()
        .flatten()
        .any(|alias| alias.interval.covers(day) && alias.value != isin)
    {
        return Err(CONFLICT);
    }
    let alias = secid.is_empty().then(|| AliasUpsert {
        namespace: AliasNamespace::MoexSecid,
        value: code.to_owned(),
        instrument,
        interval: AliasInterval {
            valid_from: day,
            valid_to: Some(following),
        },
        source: MOEX_ISS_SPLIT_SOURCE,
    });
    Ok((
        instrument,
        SplitIdentity {
            secid: code.to_owned(),
            isin,
            reference,
        },
        alias,
    ))
}

fn split_event(
    batch: &Batch,
    row: &StockSplit,
    instrument: InstrumentId,
    identity: Option<SplitIdentity>,
) -> Event {
    let date = row.trade_date();
    let mut provenance = batch.origin.declare(Provenance::new(
        MOEX_ISS_SPLIT_SOURCE,
        raw_hash(row.raw_row()),
        ParserVersion(PARSER.to_owned()),
    ));
    if let Some(identity) = &identity {
        provenance = provenance.with_source_operation_id(identity.row_key(date));
    }
    Event {
        id: EventId::new_random(),
        owner: batch.owner,
        account: batch.account,
        idempotency_key: identity
            .as_ref()
            .map(|identity| identity.idempotency_key(batch.account, date)),
        kind: EventKind::CorporateAction {
            action: CorporateAction::Split {
                instrument,
                effective_date: date,
                ratio: row.ratio(),
                identity,
            },
        },
        dates: EventDates {
            trade: Some(TradeDate(date)),
            ..EventDates::empty()
        },
        order: EffectiveOrder::new(date, 0),
        legs: Vec::new(),
        provenance,
        relation: Relation::None,
        confidence: Confidence::Known,
    }
}

fn action_slot(event: &Event) -> Option<Slot> {
    match event.kind {
        EventKind::CorporateAction {
            action:
                CorporateAction::Split {
                    instrument,
                    effective_date,
                    ..
                },
        } => Some((instrument, effective_date)),
        EventKind::CorporateAction {
            action:
                CorporateAction::Conversion {
                    predecessor,
                    successor,
                    effective_date,
                    ..
                },
        } if predecessor == successor => Some((predecessor, effective_date)),
        _ => None,
    }
}

fn position_instruments(event: &Event) -> impl Iterator<Item = InstrumentId> + '_ {
    event
        .legs
        .iter()
        .filter_map(|leg| leg.quantity.and(leg.instrument))
        .chain(action_slot(event).map(|(instrument, _)| instrument))
}

fn complete_through(event: &Event, through: Date) -> bool {
    quantity::includes(event, quantity::QuantityCut::Through(through))
}

#[derive(Default)]
struct MovementKeys<'a> {
    source: HashMap<(iaam_core::ids::SourceId, Option<AccountId>, &'a str), EventId>,
    idempotency: HashMap<&'a str, EventId>,
}

impl<'a> MovementKeys<'a> {
    fn source_key(
        event: &'a Event,
        scope: dedup::IdentityScope,
    ) -> Option<(iaam_core::ids::SourceId, Option<AccountId>, &'a str)> {
        Some((
            event.provenance.source(),
            (scope == dedup::IdentityScope::Account).then_some(event.account),
            event.provenance.source_operation_id()?,
        ))
    }

    fn existing(&self, event: &'a Event, scope: dedup::IdentityScope) -> Option<EventId> {
        Self::source_key(event, scope)
            .and_then(|key| self.source.get(&key))
            .copied()
            .or_else(|| {
                event
                    .idempotency_key
                    .as_deref()
                    .and_then(|key| self.idempotency.get(key))
                    .copied()
            })
    }

    fn index(&mut self, event: &'a Event, scope: dedup::IdentityScope) {
        if let Some(key) = Self::source_key(event, scope) {
            self.source.entry(key).or_insert(event.id);
        }
        if let Some(key) = event.idempotency_key.as_deref() {
            self.idempotency.entry(key).or_insert(event.id);
        }
    }
}

pub(super) fn plan_and_write(tx: &mut dyn StoreTx, batch: Batch) -> Result<BatchResult, AppError> {
    let history = tx.load_events(batch.owner)?;
    let effective =
        iaam_core::event::correction::resolve(&history).map_err(AppError::Correction)?;
    let mut result = BatchResult {
        binding_recorded: false,
        position_confirmation_blocked: false,
        movements: HashMap::new(),
        splits: Vec::new(),
        appended: Vec::new(),
        refusals: Vec::new(),
    };
    let mut keys = MovementKeys::default();
    for event in &history {
        keys.index(event, batch.scope);
    }
    // Incoming identities are admitted immediately before the quantity effect;
    // a refused movement never occupies its slot in the proposed history.
    let mut proposed = Vec::new();
    for event in &batch.movements {
        if let Some(existing) = keys.existing(event, batch.scope) {
            result
                .movements
                .insert(event.id, Ok(Recorded::Duplicate { existing }));
        } else {
            proposed.push(event);
        }
    }
    let incoming: HashSet<_> = proposed.iter().map(|event| event.id).collect();
    let account = batch.account;
    let effective: Vec<_> = effective
        .into_iter()
        .filter(|event| event.account == account)
        .collect();
    let effective_ids: HashSet<_> = effective.iter().map(|event| event.id).collect();
    let historical: Vec<_> = history
        .iter()
        .filter(|event| event.account == account)
        .collect();
    let mut active_refusals = BTreeMap::<RefusalKey, &Event>::new();
    let mut historical_refusals = BTreeMap::<RefusalKey, EventId>::new();
    let mut pending_by_instrument = BTreeMap::<InstrumentId, BTreeSet<(Date, String)>>::new();
    for event in historical.iter().copied() {
        if !matches!(event.relation, Relation::Reversal { .. })
            && let Some(key) = gap_marker(event)
        {
            historical_refusals.insert(key.clone(), event.id);
            if effective_ids.contains(&event.id) {
                pending_by_instrument
                    .entry(key.1)
                    .or_default()
                    .insert((key.2, key.0.clone()));
                active_refusals.insert(key, event);
            }
        }
    }
    let mut extra_events = Vec::new();
    // What the fold cannot prove. A gap in positions is a statement that an
    // attempt was handed rows it did not take; the quantity in that span is
    // therefore unproven, and a split over it would scale a balance the
    // journal never established. This sync's own refused rows are dated by the
    // sync start, an effective recorded gap by its period.
    let mut unproven_from = batch.position_gap_from;
    for event in &effective {
        if let EventKind::ImportCoverageGap {
            period,
            dimensions,
            rows,
            ..
        } = &event.kind
            && period.from < batch.from
            && dimensions.contains(&Dimension::Positions)
            && rows
                .iter()
                .any(|row| row.split.is_none() && row.dimensions.contains(&Dimension::Positions))
        {
            unproven_from = Some(unproven_from.map_or(period.from, |known| known.min(period.from)));
        }
    }
    let mut possible_instruments = BTreeSet::new();
    for event in effective.iter().copied().chain(proposed.iter().copied()) {
        possible_instruments.extend(position_instruments(event));
    }
    possible_instruments.extend(active_refusals.keys().map(|key| key.1));
    let mut candidates = Vec::new();
    let mut uncertain_all = false;
    if let Some(register) = &batch.register {
        let binding = tx.broker_account_binding(batch.owner, account, &batch.broker)?;
        match binding.as_deref() {
            Some(number) if number == batch.number => {}
            None if batch.discovered => {
                tx.record_broker_account_binding(
                    batch.owner,
                    account,
                    &batch.broker,
                    batch.number.clone(),
                )?;
                result.binding_recorded = true;
            }
            _ => {
                return Err(AppError::Conflict {
                    what: "MOEX split position binding changed during sync".to_owned(),
                });
            }
        }
        match register {
            Err(reason) => {
                uncertain_all = true;
                result.refusals.push(SplitRefusal {
                    row: "split-register".to_owned(),
                    date: batch.through,
                    reason: format!("MOEX ISS split register unavailable or malformed: {reason}"),
                    raw: String::new(),
                    position: None,
                });
            }
            Ok(rows) => {
                let aliases = tx.list_sourced_aliases()?;
                let mut index: AliasIndex<'_> = BTreeMap::new();
                let mut isins = BTreeMap::<_, Vec<_>>::new();
                for alias in &aliases {
                    index
                        .entry((alias.namespace, &alias.value))
                        .or_default()
                        .push(alias);
                    if alias.namespace == AliasNamespace::Isin {
                        isins.entry(alias.instrument).or_default().push(alias);
                    }
                }
                let mut hints = BTreeMap::<&str, BTreeSet<_>>::new();
                for instrument in &batch.instruments {
                    if possible_instruments.contains(&instrument.id) {
                        hints
                            .entry(&instrument.symbol)
                            .or_default()
                            .insert(instrument.id);
                    }
                }
                for alias in &aliases {
                    if matches!(
                        alias.namespace,
                        AliasNamespace::Ticker | AliasNamespace::MoexSecid
                    ) && possible_instruments.contains(&alias.instrument)
                    {
                        hints
                            .entry(&alias.value)
                            .or_default()
                            .insert(alias.instrument);
                    }
                }
                let mut prior_iss = BTreeMap::new();
                for event in &historical {
                    if event.provenance.source() == MOEX_ISS_SPLIT_SOURCE
                        && let Some(row) = event.provenance.source_operation_id()
                    {
                        prior_iss.insert(row, *event);
                    }
                }
                for row in rows.iter().filter(|row| row.trade_date() <= batch.through) {
                    let row_key = format!("{}:{}", row.secid(), row.trade_date());
                    let prior = prior_iss.get(row_key.as_str()).copied();
                    match proof(row, &index, &isins) {
                        Ok((instrument, identity, alias)) => {
                            let mut refusal = None;
                            if let Some(prior) = prior {
                                let same = matches!(prior.kind, EventKind::CorporateAction { action: CorporateAction::Split {
                                    instrument: old_instrument, ratio, identity: Some(ref old_identity), ..
                                } } if instrument == old_instrument && ratio == row.ratio() && identity.isin == old_identity.isin);
                                // A clean retraction and a proven replacement look
                                // alike from the historical row alone: both leave it
                                // ineffective. Only the replacement has an effective
                                // action in the slot, and that action is judged on its
                                // own terms below. Refusing here would write a gap
                                // marker over a position the replacement already
                                // establishes correctly.
                                let replaced = effective.iter().any(|active| {
                                    action_slot(active) == Some((instrument, row.trade_date()))
                                });
                                if !same || (!effective_ids.contains(&prior.id) && !replaced) {
                                    refusal = Some(if same {
                                        "ISS split was retracted or superseded; explicit correction required"
                                    } else {
                                        "ISS split changed terms or dated identity; explicit correction required"
                                    });
                                }
                                if let Some((old, _)) = action_slot(prior)
                                    && old != instrument
                                {
                                    candidates.push(Candidate {
                                        row,
                                        event: split_event(&batch, row, old, None),
                                        alias: None,
                                        refusal,
                                    });
                                }
                            }
                            if prior.is_some() || possible_instruments.contains(&instrument) {
                                candidates.push(Candidate {
                                    row,
                                    event: split_event(&batch, row, instrument, Some(identity)),
                                    alias,
                                    refusal,
                                });
                            }
                        }
                        Err(reason) => {
                            let mut relevant =
                                hints.get(row.secid().as_str()).cloned().unwrap_or_default();
                            if let Some((instrument, _)) = prior.and_then(action_slot) {
                                relevant.insert(instrument);
                            }
                            if let Some((_, _, isin, _)) =
                                MOEX_SPLIT_NOTICES.iter().find(|(code, day, _, _)| {
                                    *code == row.secid().as_str() && *day == row.trade_date()
                                })
                            {
                                relevant.extend(
                                    at(&index, AliasNamespace::Isin, isin, row.trade_date())
                                        .into_iter()
                                        .map(|alias| alias.instrument)
                                        .filter(|instrument| {
                                            possible_instruments.contains(instrument)
                                        }),
                                );
                            }
                            for instrument in relevant {
                                candidates.push(Candidate {
                                    row,
                                    event: split_event(&batch, row, instrument, None),
                                    alias: None,
                                    refusal: Some(reason),
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    let mut active_slots = BTreeMap::<Slot, Vec<&Event>>::new();
    for event in &effective {
        if let Some(slot) = action_slot(event) {
            active_slots.entry(slot).or_default().push(event);
        }
    }
    let mut candidate_slots = BTreeMap::<Slot, Vec<EventId>>::new();
    for candidate in &candidates {
        if candidate.refusal.is_none()
            && let Some(slot) = action_slot(&candidate.event)
        {
            candidate_slots
                .entry(slot)
                .or_default()
                .push(candidate.event.id);
        }
    }
    let historical_slots = historical
        .iter()
        .filter_map(|event| action_slot(event))
        .collect::<BTreeSet<_>>();
    let prospective: HashMap<_, _> = candidates
        .iter()
        .map(|candidate| (candidate.event.id, candidate))
        .collect();
    let mut ordered: Vec<_> = effective
        .iter()
        .copied()
        .chain(proposed.iter().copied())
        .filter(|event| {
            gap_marker(event).is_none()
                && (quantity::has_effect(event) || incoming.contains(&event.id))
        })
        .chain(candidates.iter().map(|candidate| &candidate.event))
        .collect();
    let mut boundary_movements = BTreeSet::new();
    let mut untimed_boundary = BTreeSet::new();
    for event in &ordered {
        if !prospective.contains_key(&event.id) && action_slot(event).is_none() {
            for instrument in position_instruments(event) {
                let slot = (instrument, quantity::day(event));
                boundary_movements.insert(slot);
                if quantity::moment(event).is_none() {
                    untimed_boundary.insert(slot);
                }
            }
        }
    }
    quantity::sort_with_pending(&mut ordered, |event| {
        incoming.contains(&event.id) || prospective.contains_key(&event.id)
    });
    let contour = ContourDefinition::new(ContourId::new_random(), ContourVersion(1), [account]);
    let rules = RuleRegistry::with_defaults();
    let instrument_kinds = BTreeMap::new();
    let ctx = ProjectionContext {
        contour: &contour,
        rules: &rules,
        lot_rule: LotRuleVersion(1),
        instrument_kinds: &instrument_kinds,
    };
    let mut fold = QuantityFold::new(&ctx);
    let mut rejected_units = BTreeSet::new();
    let remove_pending =
        |key: &RefusalKey, pending: &mut BTreeMap<InstrumentId, BTreeSet<(Date, String)>>| {
            if let Some(rows) = pending.get_mut(&key.1) {
                rows.remove(&(key.2, key.0.clone()));
            }
        };
    let mut append = Vec::new();
    for event in ordered {
        if let Some(candidate) = prospective.get(&event.id) {
            let (instrument, day) = action_slot(event).expect("split candidate has a slot");
            let key = PositionKey {
                account,
                instrument,
            };
            let marker_key = key_for(candidate.row, instrument);
            let pending_prior = pending_by_instrument
                .get(&instrument)
                .and_then(|rows| rows.first())
                .is_some_and(|(first, _)| *first < day);
            let current = fold
                .balances()
                .position(&key)
                .unwrap_or_else(Quantity::zero);
            let active = active_slots
                .get(&(instrument, day))
                .map(Vec::as_slice)
                .unwrap_or_default();
            let had_slot = historical_slots.contains(&(instrument, day));
            if current.0.is_zero()
                && !had_slot
                && !rejected_units.contains(&instrument)
                && !active_refusals.contains_key(&marker_key)
            {
                continue;
            }
            let mut reason = candidate.refusal.map(str::to_owned);
            let mut typed = SplitRefusalReason::Unknown;
            if reason.is_none() {
                if active.len() > 1
                    || candidate_slots
                        .get(&(instrument, day))
                        .is_some_and(|list| list.len() > 1)
                {
                    reason = Some(
                        "multiple dated adjustments share the same account and instrument slot"
                            .to_owned(),
                    );
                } else if let [active] = active {
                    let same = match active.kind {
                        EventKind::CorporateAction {
                            action: CorporateAction::Split { ratio, .. },
                        } => ratio == candidate.row.ratio(),
                        _ => {
                            let proved_boundary = active.order.source_time()
                                == Some(time::Time::MIDNIGHT)
                                || !boundary_movements.contains(&(instrument, day));
                            proved_boundary
                                && fold
                                    .legacy_split_matches(active, candidate.row.ratio())
                                    .map_err(AppError::from_projection)?
                        }
                    };
                    if same && !active_refusals.contains_key(&marker_key) {
                        result.splits.push(Recorded::Duplicate {
                            existing: active.id,
                        });
                        continue;
                    }
                    if same
                        && !pending_prior
                        && !rejected_units.contains(&instrument)
                        && !untimed_boundary.contains(&(instrument, day))
                        && fold
                            .preflight_split(event)
                            .map_err(AppError::from_projection)?
                            .is_none()
                    {
                        if let Some(old) = active_refusals.remove(&marker_key) {
                            extra_events.push(resolve_gap(old, batch.origin));
                            remove_pending(&marker_key, &mut pending_by_instrument);
                        }
                        result.splits.push(Recorded::Duplicate {
                            existing: active.id,
                        });
                        continue;
                    }
                    typed = SplitRefusalReason::EquivalentInvalidated;
                    reason = Some("existing adjustment overlaps the split boundary; explicit correction required".to_owned());
                } else if unproven_from.is_some_and(|start| start <= day) {
                    reason = Some(
                        "position coverage before the split boundary is incomplete; the quantity before the split is not established"
                            .to_owned(),
                    );
                } else if had_slot {
                    reason = Some("a prior adjustment was retracted or superseded; explicit correction required".to_owned());
                } else if pending_prior
                    || rejected_units.contains(&instrument)
                    || !current.0.is_positive()
                {
                    reason = Some("position before split is not established".to_owned());
                } else if untimed_boundary.contains(&(instrument, day)) {
                    reason = Some(
                        "date-only movement at split boundary has unknown order or units"
                            .to_owned(),
                    );
                } else if let Some(failure) = fold
                    .preflight_split(event)
                    .map_err(AppError::from_projection)?
                {
                    typed = match failure {
                        PositionFailure::SplitQuantityNotRepresentable { .. } => {
                            SplitRefusalReason::QuantityNotRepresentable
                        }
                        PositionFailure::SplitLotNotRepresentable { .. } => {
                            SplitRefusalReason::LotNotRepresentable
                        }
                        PositionFailure::SplitEquivalentInvalidated { .. } => {
                            SplitRefusalReason::EquivalentInvalidated
                        }
                        _ => SplitRefusalReason::Unknown,
                    };
                    reason = Some(format!("split quantity is unsupported: {failure:?}"));
                }
            }
            if let Some(reason) = reason {
                rejected_units.insert(instrument);
                let detail = BoundaryRefusal {
                    instrument,
                    effective_date: day,
                    reason: typed,
                };
                let mut finding = SplitRefusal::from_row(candidate.row, reason);
                finding.position = Some(detail);
                result.refusals.push(finding);
                if !active_refusals.contains_key(&marker_key) {
                    extra_events.push(gap_event(
                        &batch,
                        candidate.row,
                        detail,
                        historical_refusals.get(&marker_key).copied(),
                    ));
                }
                continue;
            }
            if let Some(old) = active_refusals.remove(&marker_key) {
                extra_events.push(resolve_gap(old, batch.origin));
                remove_pending(&marker_key, &mut pending_by_instrument);
            }
            if let Some(alias) = &candidate.alias {
                tx.record_alias(alias.clone())?;
            }
            fold.apply(event, &ctx).map_err(AppError::from_projection)?;
            append.push((event, true));
        } else {
            let incoming_row = incoming.contains(&event.id);
            if incoming_row {
                if let Some(existing) = keys.existing(event, batch.scope) {
                    result
                        .movements
                        .insert(event.id, Ok(Recorded::Duplicate { existing }));
                    continue;
                }
                if let EventKind::SecuritiesTransferOut {
                    instrument,
                    quantity,
                } = event.kind
                {
                    let key = PositionKey {
                        account: event.account,
                        instrument,
                    };
                    let held = fold
                        .balances()
                        .position(&key)
                        .unwrap_or_else(Quantity::zero);
                    let unknown = uncertain_all
                        || pending_by_instrument
                            .get(&instrument)
                            .and_then(|rows| rows.first())
                            .is_some_and(|(boundary, _)| *boundary <= quantity::day(event))
                        || rejected_units.contains(&instrument)
                        || fold
                            .book()
                            .unprojected_position(&LotKey {
                                account,
                                instrument,
                            })
                            .is_some_and(|failure| failure.reason.split_boundary().is_some());
                    if unknown || held.0 < quantity.0 {
                        let reason = if unknown {
                            "outbound securities transfer has unknown position units at a split boundary"
                        } else {
                            "outbound securities transfer would take position below zero"
                        };
                        result.movements.insert(event.id, Err(reason.to_owned()));
                        continue;
                    }
                }
                keys.index(event, batch.scope);
                append.push((event, false));
            }
            if quantity::has_effect(event)
                && (complete_through(event, batch.through) || incoming_row)
            {
                fold.apply(event, &ctx).map_err(AppError::from_projection)?;
            }
        }
    }
    result.position_confirmation_blocked = active_refusals.keys().any(|key| key.2 <= batch.through);
    let events: Vec<_> = append
        .iter()
        .map(|(event, _)| (*event).clone())
        .chain(extra_events)
        .collect();
    let appended_expected = events.len();
    crate::scenarios::ingest::refuse_malformed(&events)?;
    let sent = events.clone();
    let appended = tx.append_events_in_order(events, batch.scope)?;
    if appended.len() != appended_expected {
        return Err(AppError::Store(
            "wrong number of split batch append results".to_owned(),
        ));
    }
    result.appended = sent.into_iter().zip(appended.iter().cloned()).collect();
    for ((event, is_split), recorded) in append.into_iter().zip(appended) {
        if is_split {
            result.splits.push(recorded);
        } else {
            result.movements.insert(event.id, Ok(recorded));
        }
    }
    Ok(result)
}
