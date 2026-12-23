//! The relational journal (spec §4).
//!
//! Task 4 wrote the pure row shapes and the `EventKind` mapper ([`rows`],
//! [`kind`]). Task 6 added [`read`], the two-phase read's bulk-hydration
//! half. Task 7 added [`write`] — the one insert primitive — and the
//! `SqliteStore` write methods below, which route every write path through
//! it. Task 8 replaces `events.rs` wholesale: [`query`] is the paginated
//! journal listing and the source-category projection, [`reads`] is the
//! remaining whole-journal and narrowed reads (`load_events`, account
//! activity, control assertions), and [`chain`] is the correction-chain
//! walk. None of the three reach into `payload` — that column is gone — and
//! none of them extract or iterate a JSON path: every predicate that used
//! to reach into the JSON document is now a predicate over a column, per
//! spec §6.
//!
//! No `pub(crate) use` re-export lives here: `write` is reached from outside
//! this module (`bundle.rs`) through the module-qualified path
//! `crate::journal::write::insert_event_in`, the same way a sibling
//! submodule inside this one reaches another's private items directly
//! (`read.rs` does that for `kind::from_rows`). [`category_index`], the
//! `event_category_assignments` projection, is reached from `write` the same
//! way, and [`SqliteStore::rebuild_category_index`] below is the public door
//! the application layer rebuilds it through.
//!
//! `find_duplicate` and [`Appended`] live here rather than in one of the
//! read modules because both write paths below need them and neither read
//! module does.
mod category_index;
mod chain;
mod kind;
pub mod query;
pub(crate) mod read;
pub mod reads;
mod rows;
pub(crate) mod splits;
pub(crate) mod write;

use iaam_core::dates::EffectiveOrder;
use iaam_core::event::Event;
use iaam_core::ids::{EventId, OwnerId};
use iaam_core::reconciliation::evidence::IdentityScope;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

pub use chain::{
    CHAIN_STEP_BACK_SQL, CHAIN_STEP_FORWARD_SQL, RELATIONS_TO_TARGET_SQL, RecordedEvent, Removal,
};
pub use query::{JournalCursor, JournalQuery, SourceCategoryQuery};
pub(crate) use read::hydrate;
use reads::load_owner_events;
pub use reads::{AccountActivityRecord, BrokerJournalKeys, ControlAssertionRecord};
// `CUSTODY_REFERENCE_COLUMNS` alone, not the rest of `write`'s API: the
// schema-coverage test (`tests/schema_coverage.rs`) needs the ground-truth
// list to check the schema against, and nothing else in `write` is meant to
// be reachable from outside this crate (see the module doc above).
pub use write::CUSTODY_REFERENCE_COLUMNS;

use crate::{SqliteStore, StoreError, reference::load_aliases};

/// What happened while attempting to record.
///
/// A retry is not an error: a repeated call with the same key must return
/// the same result; otherwise, a client that did not receive a response cannot
/// safely retry the request (§10.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Appended {
    Inserted { id: EventId },
    Duplicate { existing: EventId },
}

/// Find a duplicate by keys from strongest to weakest (§10.6).
///
/// The natural key “account + date + amount” is intentionally absent here:
/// two identical purchases on the same day are a legitimate situation, and merging
/// them would mean losing the fact.
pub(crate) fn find_duplicate(
    conn: &Connection,
    event: &Event,
    identity_scope: IdentityScope,
) -> Result<Option<EventId>, StoreError> {
    if let Some(operation) = event.provenance.source_operation_id() {
        let found = match identity_scope {
            IdentityScope::Source => lookup(
                conn,
                "SELECT id FROM events WHERE owner = ?1 AND source = ?2 AND source_operation_id = ?3",
                params![
                    event.owner.inner().to_string(),
                    event.provenance.source().inner().to_string(),
                    operation
                ],
            )?,
            IdentityScope::Account => lookup(
                conn,
                "SELECT id FROM events
                 WHERE owner = ?1 AND source = ?2 AND account = ?3 AND source_operation_id = ?4",
                params![
                    event.owner.inner().to_string(),
                    event.provenance.source().inner().to_string(),
                    event.account.inner().to_string(),
                    operation
                ],
            )?,
        };
        if found.is_some() {
            return Ok(found);
        }
    }
    if let Some(key) = event.idempotency_key.as_deref() {
        let found = lookup(
            conn,
            "SELECT id FROM events WHERE owner = ?1 AND idempotency_key = ?2",
            params![event.owner.inner().to_string(), key],
        )?;
        if found.is_some() {
            return Ok(found);
        }
    }
    lookup(
        conn,
        "SELECT id FROM events WHERE id = ?1",
        params![event.id.inner().to_string()],
    )
}

fn lookup(
    conn: &Connection,
    sql: &str,
    parameters: &[&dyn rusqlite::ToSql],
) -> Result<Option<EventId>, StoreError> {
    let found: Option<String> = conn
        .query_row(sql, parameters, |row| row.get(0))
        .optional()?;
    Ok(found
        .and_then(|id| uuid::Uuid::parse_str(&id).ok())
        .map(EventId))
}

/// Parse a UUID column that names a row this store itself just wrote — an
/// unparseable value there is a corrupt database, not a caller error, so the
/// column name travels with the failure.
pub(crate) fn parse_uuid(value: &str, what: &'static str) -> Result<uuid::Uuid, StoreError> {
    uuid::Uuid::parse_str(value).map_err(|_| StoreError::NotFound {
        what,
        id: value.to_owned(),
    })
}

/// The order-assigning append, on whichever connection-level transaction is
/// open: its own from [`SqliteStore::append_event_in_order`], or the caller's
/// from [`SqliteStore::append_event_in_order_within`].
fn append_in_order(
    conn: &Connection,
    event: &Event,
    identity_scope: IdentityScope,
    row_index: usize,
) -> Result<(Appended, Option<Event>), StoreError> {
    let span = tracing::info_span!("journal_append", row_index,
        event_id = %event.id.inner(), account_id = %event.account.inner());
    let _entered = span.enter();
    if let Some(existing) =
        find_duplicate(conn, event, splits::identity_scope(event, identity_scope))?
    {
        return Ok((Appended::Duplicate { existing }, None));
    }
    let day = event.order.date();
    let used: Option<u32> = conn.query_row(
        "SELECT MAX(sequence) FROM events WHERE owner = ?1 AND effective_date = ?2",
        params![event.owner.inner().to_string(), day.to_string()],
        |row| row.get(0),
    )?;
    let stamped = Event {
        order: event.order.source_time().map_or_else(
            || EffectiveOrder::new(day, used.map_or(1, |value| value.saturating_add(1))),
            |source_time| {
                EffectiveOrder::with_source_time(
                    day,
                    source_time,
                    used.map_or(1, |value| value.saturating_add(1)),
                )
            },
        ),
        ..event.clone()
    };
    write::insert_event_in(conn, &stamped)?;
    #[cfg(any(test, feature = "test-support"))]
    crate::fault::write_completed();
    Ok((Appended::Inserted { id: stamped.id }, Some(stamped)))
}

impl SqliteStore {
    /// Record an event with an already assigned sequence.
    ///
    /// Used where the sequence is defined externally and cannot be changed:
    /// importing an archived bundle and restoring from an archive.
    ///
    /// Transactional: the duplicate check and the insert happen inside one
    /// transaction, so the write primitive's own postcondition (spec §D6) is
    /// checked, and a failure of either leaves no row behind.
    pub fn append_event(
        &mut self,
        event: &Event,
        identity_scope: IdentityScope,
    ) -> Result<Appended, StoreError> {
        let transaction = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(existing) = find_duplicate(
            &transaction,
            event,
            splits::identity_scope(event, identity_scope),
        )? {
            if splits::is_iss_split(event) {
                let history = load_owner_events(&transaction, event.owner)?;
                let known = history
                    .iter()
                    .find(|candidate| candidate.id == existing)
                    .ok_or_else(|| StoreError::SplitConflict {
                        detail: format!(
                            "ISS source row points outside account history: {}",
                            existing.inner()
                        ),
                    })?;
                splits::validate_iss_duplicate(event, known)?;
                if !splits::supersession(&history)?.stands(existing) {
                    return Err(splits::refuse_retracted(existing));
                }
            }
            return Ok(Appended::Duplicate { existing });
        }
        if splits::is_iss_split(event) {
            splits::IssAliases::new(&load_aliases(&transaction)?).validate(event)?;
        }
        if splits::may_add_split_effect(event) {
            let mut history = load_owner_events(&transaction, event.owner)?;
            history.push(event.clone());
            splits::validate_effective_slots(&history)?;
        }
        write::insert_event_in(&transaction, event)?;
        transaction.commit()?;
        Ok(Appended::Inserted { id: event.id })
    }

    /// Record an event while assigning its sequence number **in the same
    /// transaction**.
    ///
    /// Separating “get `MAX(sequence) + 1`” and “insert” is a race:
    /// two concurrent requests receive the same number, and the order
    /// within the day starts being determined by a random identifier instead of
    /// the declared semantics (§4.8). A transaction with immediate lock acquisition
    /// closes the race between processes as well, while the unique index
    /// `(owner, effective_date, sequence)` turns any remaining gap
    /// into an error instead of silently reordering entries.
    pub fn append_event_in_order(
        &mut self,
        event: &Event,
        identity_scope: IdentityScope,
    ) -> Result<Appended, StoreError> {
        self.with_immediate_transaction(
            |error| error,
            |store| store.append_event_in_order_within(event, identity_scope),
        )
    }

    /// Record an event in order inside a transaction the caller opened.
    ///
    /// The same work as [`Self::append_event_in_order`] — duplicate check,
    /// `MAX(sequence) + 1` for the day, the write and its read-back — but it
    /// neither opens nor commits a transaction. The caller demarcates one
    /// around this and everything else the request does, so a request is
    /// whole or leaves nothing (ADR 0042). `MAX(sequence)` reads the caller's
    /// own uncommitted inserts, which is what keeps the order of a batch.
    /// Called with no transaction open it refuses, naming itself
    /// (`StoreError::NoTransaction`): one event per commit is the partial write
    /// the decision removed.
    pub fn append_event_in_order_within(
        &mut self,
        event: &Event,
        identity_scope: IdentityScope,
    ) -> Result<Appended, StoreError> {
        self.require_transaction("append_event_in_order_within")?;
        let mut recorded =
            self.append_events_in_order_within(std::slice::from_ref(event), identity_scope)?;
        Ok(recorded.remove(0))
    }

    /// A journal read inside the write transaction, retained for the split
    /// invariant if a batch append follows. The caller's copy cannot change
    /// the independent history the guard will use.
    pub fn load_events_for_append_within(
        &mut self,
        owner: OwnerId,
    ) -> Result<Vec<Event>, StoreError> {
        self.require_transaction("load_events_for_append_within")?;
        let history = self.load_events(owner)?;
        self.append_history = Some((owner, history.clone()));
        Ok(history)
    }

    /// Ordered batch append. The overlap guard checks the final effective
    /// batch, not an intermediate state before a correction takes effect.
    pub fn append_events_in_order_within(
        &mut self,
        events: &[Event],
        identity_scope: IdentityScope,
    ) -> Result<Vec<Appended>, StoreError> {
        self.require_transaction("append_events_in_order_within")?;
        let cache = self.append_history.take();
        let mut cache = cache;
        let mut histories = std::collections::BTreeMap::new();
        for owner in events
            .iter()
            .filter(|event| splits::may_add_split_effect(event))
            .map(|event| event.owner)
            .collect::<std::collections::BTreeSet<_>>()
        {
            let history = if cache
                .as_ref()
                .is_some_and(|(cached_owner, _)| *cached_owner == owner)
            {
                cache.take().map_or_else(Vec::new, |(_, history)| history)
            } else {
                self.load_events(owner)?
            };
            histories.insert(owner, history);
        }
        if histories.is_empty() {
            return events
                .iter()
                .enumerate()
                .map(|(row_index, event)| {
                    append_in_order(&self.conn, event, identity_scope, row_index)
                        .map(|(result, _)| result)
                })
                .collect();
        }

        let aliases = if events.iter().any(splits::is_iss_split) {
            match self.append_aliases.take() {
                Some(aliases) => aliases,
                None => self.list_aliases()?,
            }
        } else {
            Vec::new()
        };
        let alias_index = splits::IssAliases::new(&aliases);
        let savepoint = self.conn.savepoint()?;
        let mut recorded = Vec::with_capacity(events.len());
        let mut iss_retries = Vec::new();
        for (row_index, event) in events.iter().enumerate() {
            let (result, stamped) = append_in_order(&savepoint, event, identity_scope, row_index)?;
            if let Some(history) = histories.get_mut(&event.owner) {
                if let Appended::Duplicate { existing } = result
                    && splits::is_iss_split(event)
                {
                    let known = history
                        .iter()
                        .find(|candidate| candidate.id == existing)
                        .ok_or_else(|| StoreError::SplitConflict {
                            detail: format!(
                                "ISS source row points outside account history: {}",
                                existing.inner()
                            ),
                        })?;
                    splits::validate_iss_duplicate(event, known)?;
                    iss_retries.push((event.owner, existing));
                }
                if stamped.is_some() && splits::is_iss_split(event) {
                    alias_index.validate(event)?;
                }
                history.extend(stamped);
            }
            recorded.push(result);
        }
        for (owner, history) in &histories {
            splits::validate_effective_slots(history)?;
            if iss_retries
                .iter()
                .any(|(retry_owner, _)| retry_owner == owner)
            {
                let effective = splits::supersession(history)?;
                for (_, existing) in iss_retries
                    .iter()
                    .filter(|(retry_owner, _)| retry_owner == owner)
                {
                    if !effective.stands(*existing) {
                        return Err(splits::refuse_retracted(*existing));
                    }
                }
            }
        }
        savepoint.commit()?;
        Ok(recorded)
    }

    /// Recomputes the owner's whole `event_category_assignments` projection
    /// from the journal and the currently active category rules.
    ///
    /// This is the door the application layer calls after a category rule is
    /// created, edited (retire-then-create) or retired (spec §4.7): a rule
    /// change is the one event this crate cannot fold into an incremental
    /// `assign_for` on append, since it can change what every past event in
    /// the journal decomposes to, not just a newly appended one. Returns how
    /// many of the owner's events came out decomposed.
    pub fn rebuild_category_index(&mut self, owner: OwnerId) -> Result<u32, StoreError> {
        let transaction = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let decomposed = category_index::rebuild(&transaction, owner)?;
        transaction.commit()?;
        Ok(decomposed)
    }

    /// Recomputes the owner's `event_category_assignments` projection inside
    /// the caller's transaction (ADR 0042 point 1).
    ///
    /// Refuses to run outside `with_immediate_transaction`, so a rule change
    /// and its projection rebuild commit or roll back together.
    pub fn rebuild_category_index_within(&mut self, owner: OwnerId) -> Result<u32, StoreError> {
        self.require_transaction("rebuild_category_index_within")?;
        let decomposed = category_index::rebuild(&self.conn, owner)?;
        #[cfg(any(test, feature = "test-support"))]
        crate::fault::write_completed();
        Ok(decomposed)
    }

    /// The revision a stored `event_category_assignments` row must match to
    /// still be current: the highest active `category_rules.version` the
    /// owner has right now, or `0` with none (spec §4.7).
    pub fn category_index_revision(&self, owner: OwnerId) -> Result<i64, StoreError> {
        category_index::revision(&self.conn, owner)
    }
}
