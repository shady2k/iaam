use crate::journal::{hydrate, parse_uuid};
use crate::{SqliteStore, StoreError};
use iaam_core::ids::{EventId, OwnerId, PrincipalId};
use rusqlite::{OptionalExtension, params};
use serde_json::Value;

/// One reversible standing decision recorded by this instance.
///
/// The decision table is an append-only review index, not a second mutable
/// source of truth. It is not the “second place recording where a fact came
/// from” warned about by [`iaam_core::event::provenance::Provenance::declared_by`]:
/// standing decisions are not journal facts and their typed records have no
/// common provenance-bearing row on which to store the actor. This table is
/// therefore the one place that joins their actor, operation and immutable
/// decision snapshot for the owner's bounded review. The route writes the typed
/// decision before this index row; if the index insert fails, the route returns
/// the error and the typed decision remains authoritative, while the review
/// deliberately omits an actor rather than inventing one.
///
/// `undo` is a snapshot of the undo promised by the operation when this
/// decision was recorded. It is kept per history row so a later contract change
/// does not rewrite what the owner was told would reverse an earlier act.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredDecision {
    pub operation: String,
    pub declared_by: Option<PrincipalId>,
    pub actor_scope: Option<String>,
    pub subject: String,
    pub decision: Value,
    pub undo: String,
    pub recorded_at: String,
}

/// One entry to append to `decision_history`.
#[derive(Debug, Clone)]
pub struct NewDecision<'a> {
    pub owner: OwnerId,
    pub declared_by: Option<PrincipalId>,
    pub operation: &'a str,
    pub subject: &'a str,
    pub decision: &'a Value,
    pub undo: &'a str,
}

impl SqliteStore {
    #[allow(clippy::too_many_arguments)]
    pub fn record_decision(
        &mut self,
        owner: OwnerId,
        declared_by: Option<PrincipalId>,
        operation: &str,
        subject: &str,
        decision: &Value,
        undo: &str,
    ) -> Result<(), StoreError> {
        insert_decision(
            &self.conn,
            &NewDecision {
                owner,
                declared_by,
                operation,
                subject,
                decision,
                undo,
            },
        )
    }

    /// Append one decision row inside the caller's transaction.
    pub fn record_decision_within(&mut self, entry: &NewDecision<'_>) -> Result<(), StoreError> {
        self.require_transaction("record_decision_within")?;
        insert_decision(&self.conn, entry)?;
        #[cfg(any(test, feature = "test-support"))]
        crate::fault::write_completed();
        Ok(())
    }

    pub fn list_decisions(
        &self,
        owner: OwnerId,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<Vec<StoredDecision>, StoreError> {
        let mut rows = Vec::new();
        let mut statement = self.conn.prepare(
            "SELECT operation, declared_by, subject, decision, undo, recorded_at
             FROM decision_history
             WHERE owner = ?1
               AND (?2 IS NULL OR substr(recorded_at, 1, 10) >= ?2)
               AND (?3 IS NULL OR substr(recorded_at, 1, 10) <= ?3)
             ORDER BY recorded_at, id",
        )?;
        let decisions =
            statement.query_map(params![owner.inner().to_string(), from, to], |row| {
                let declared_by: Option<String> = row.get(1)?;
                let decision: String = row.get(3)?;
                Ok((
                    row.get::<_, String>(0)?,
                    declared_by,
                    row.get::<_, String>(2)?,
                    decision,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                ))
            })?;
        for row in decisions {
            let (operation, declared_by, subject, decision, undo, recorded_at) = row?;
            let actor = parse_principal(declared_by.as_deref())?;
            rows.push(StoredDecision {
                operation,
                actor_scope: self.scope_for(owner, declared_by.as_deref())?,
                declared_by: actor,
                subject,
                decision: serde_json::from_str(&decision).map_err(StoreError::EventEncode)?,
                undo,
                recorded_at,
            });
        }

        let mut statement = self.conn.prepare(
            "SELECT id, recorded_at, declared_by
             FROM events
             WHERE owner = ?1
               AND declared_by IS NOT NULL
               AND (?2 IS NULL OR substr(recorded_at, 1, 10) >= ?2)
               AND (?3 IS NULL OR substr(recorded_at, 1, 10) <= ?3)
             ORDER BY recorded_at, id",
        )?;
        let events = statement.query_map(params![owner.inner().to_string(), from, to], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        let mut declared_events = Vec::new();
        for row in events {
            let (id, recorded_at, declared_by) = row?;
            declared_events.push((EventId(parse_uuid(&id, "event")?), recorded_at, declared_by));
        }
        let ids: Vec<EventId> = declared_events.iter().map(|(id, _, _)| *id).collect();
        let mut by_id: std::collections::HashMap<EventId, iaam_core::event::Event> =
            hydrate(&self.conn, &ids)?
                .into_iter()
                .map(|event| (event.id, event))
                .collect();
        for (id, recorded_at, declared_by) in declared_events {
            let Some(event) = by_id.remove(&id) else {
                continue;
            };
            let actor = parse_principal(declared_by.as_deref())?;
            rows.push(StoredDecision {
                operation: "journal_event".to_owned(),
                declared_by: actor,
                actor_scope: self.scope_for(owner, declared_by.as_deref())?,
                subject: id.inner().to_string(),
                decision: serde_json::to_value(&event).map_err(StoreError::EventEncode)?,
                undo: "submit_corrections".to_owned(),
                recorded_at,
            });
        }
        rows.sort_by(|left, right| {
            left.recorded_at
                .cmp(&right.recorded_at)
                .then_with(|| left.subject.cmp(&right.subject))
        });
        Ok(rows)
    }

    fn scope_for(&self, owner: OwnerId, token: Option<&str>) -> Result<Option<String>, StoreError> {
        let Some(token) = token else { return Ok(None) };
        self.conn
            .query_row(
                "SELECT scope FROM api_tokens WHERE owner = ?1 AND id = ?2",
                params![owner.inner().to_string(), token],
                |row| row.get(0),
            )
            .optional()
            .map_err(StoreError::from)
    }
}

fn insert_decision(conn: &rusqlite::Connection, entry: &NewDecision<'_>) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO decision_history
             (owner, declared_by, operation, subject, decision, undo, recorded_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            entry.owner.inner().to_string(),
            entry.declared_by.map(|id| id.inner().to_string()),
            entry.operation,
            entry.subject,
            serde_json::to_string(entry.decision).map_err(StoreError::EventEncode)?,
            entry.undo,
            crate::now(),
        ],
    )?;
    Ok(())
}

fn parse_principal(value: Option<&str>) -> Result<Option<PrincipalId>, StoreError> {
    value
        .map(|id| {
            uuid::Uuid::parse_str(id)
                .map(PrincipalId)
                .map_err(|_| StoreError::NotFound {
                    what: "token",
                    id: id.to_owned(),
                })
        })
        .transpose()
}
