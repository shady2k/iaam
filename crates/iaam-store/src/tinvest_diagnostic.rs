//! Read-only reads for the T-Invest reconciliation diagnostic.
//!
//! The diagnostic answers questions about one account's refused broker rows
//! and about the difference between the broker's own money movements and the
//! journal's monetary legs. It reads a copy of the database the operator was
//! handed and writes nothing: every method here is a `SELECT` over a store
//! opened with [`crate::SqliteStore::open_read_only`].
//!
//! The reads are deliberately narrow and untranslated. What may be printed is
//! decided by the command in `iaam-bootstrap`, not here: this module returns
//! the stored text (payload, reason, identifiers) and never renders it, so
//! there is one place where the allowlist lives.

use iaam_core::ids::{AccountId, OwnerId};
use rusqlite::params;
use uuid::Uuid;

use crate::{SqliteStore, StoreError};

/// One of the owner's accounts, as the diagnostic labels it.
///
/// The title is the owner's own word for the account and is read only to keep
/// a deterministic order of accounts; the report never prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticAccount {
    pub id: AccountId,
    pub title: String,
}

/// One open refusal of the T-Invest channel, with the text it was stored with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticRefusal {
    pub account: AccountId,
    /// Reconciliation dimensions the refusal withheld, `|`-joined codes.
    pub dimensions: String,
    /// The rejection sentence: names the field and says what was expected and
    /// what arrived. It may quote the source's own values, so the command maps
    /// it to a closed branch code instead of printing it.
    pub reason: String,
    /// The refused row as the sync submitted it, serialized JSON.
    pub payload: String,
}

/// One journal event of the T-Invest channel with its monetary legs summed per
/// currency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticEvent {
    pub account: AccountId,
    /// The broker's own operation identifier, where the row carried one.
    pub source_operation_id: Option<String>,
    /// The broker's word for the operation, as the channel recorded it.
    pub source_kind: Option<String>,
    /// The journal's own kind name, as stored.
    pub kind: String,
    /// Effective date, ISO `YYYY-MM-DD`.
    pub day: String,
    /// Cash effect of the event per currency, in minor units: cash, fee, tax
    /// and principal legs, the same set the core's `cash_effect` sums.
    pub cash: Vec<(String, i64)>,
}

/// A security leg of a journal event: which instrument moved and in which
/// direction. The quantity is the stored decimal text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticSecurityLeg {
    pub account: AccountId,
    pub instrument: String,
    /// Stored decimal text; the command reads its sign.
    pub quantity: String,
    /// Effective date, ISO `YYYY-MM-DD`.
    pub day: String,
}

/// The journal's cash effect on one account in one currency, through a date.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticCashTotal {
    pub account: AccountId,
    pub currency: String,
    /// Sum of cash, fee, tax and principal legs in minor units.
    pub minor: i64,
}

/// The broker's own account number one of the owner's accounts is bound to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticBinding {
    pub account: AccountId,
    pub broker_account: String,
}

/// An instrument's declared kind, or `None` where the directory states none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticInstrumentKind {
    pub instrument: String,
    pub kind: Option<String>,
}

impl SqliteStore {
    /// The owner's accounts in a stable order.
    pub fn diagnostic_accounts(
        &self,
        owner: OwnerId,
    ) -> Result<Vec<DiagnosticAccount>, StoreError> {
        let mut statement = self
            .conn
            .prepare("SELECT id, title FROM accounts WHERE owner = ?1 ORDER BY id")?;
        let rows = statement.query_map([owner.inner().to_string()], |row| {
            let id: String = row.get(0)?;
            Ok((id, row.get::<_, String>(1)?))
        })?;
        let mut accounts = Vec::new();
        for row in rows {
            let (raw, title) = row?;
            let Ok(id) = Uuid::parse_str(&raw) else {
                continue;
            };
            accounts.push(DiagnosticAccount {
                id: AccountId(id),
                title,
            });
        }
        Ok(accounts)
    }

    /// Open T-Invest refusals overlapping `[from, to]`, one per stored row.
    ///
    /// The refusal's `source` is the identifier of the broker access that
    /// performed the sync, so the channel is named through `broker_access`
    /// rather than through a prefix of the stored text.
    pub fn diagnostic_tinvest_refusals(
        &self,
        owner: OwnerId,
        from: &str,
        to: &str,
    ) -> Result<Vec<DiagnosticRefusal>, StoreError> {
        let mut statement = self.conn.prepare(
            "SELECT refusals.account, refusals.dimensions, refusals.reason, refusals.payload
             FROM sync_refusals refusals
             JOIN broker_access access
               ON access.id = refusals.source AND access.owner = refusals.owner
             WHERE refusals.owner = ?1
               AND refusals.settled = 0
               AND access.broker = 'tinkoff'
               AND refusals.range_from <= ?3
               AND refusals.range_to >= ?2
             ORDER BY refusals.account, refusals.row_key",
        )?;
        let rows = statement.query_map(params![owner.inner().to_string(), from, to], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut refusals = Vec::new();
        for row in rows {
            let (account, dimensions, reason, payload) = row?;
            refusals.push(DiagnosticRefusal {
                account: parse_account(&account)?,
                dimensions,
                reason,
                payload,
            });
        }
        Ok(refusals)
    }

    /// Journal events of the T-Invest channel effective in `[from, to]`.
    pub fn diagnostic_tinvest_events(
        &self,
        owner: OwnerId,
        from: &str,
        to: &str,
    ) -> Result<Vec<DiagnosticEvent>, StoreError> {
        let mut statement = self.conn.prepare(
            "SELECT events.id, events.account, events.kind, events.effective_date,
                    events.source_operation_id, events.source_kind,
                    legs.currency,
                    SUM(legs.amount)
             FROM events
             JOIN broker_access access
               ON access.id = events.source AND access.owner = events.owner
             LEFT JOIN event_legs legs
               ON legs.event = events.id
              AND legs.kind IN ('cash', 'fee', 'tax', 'principal')
              AND legs.account = events.account
             WHERE events.owner = ?1
               AND events.effective_date >= ?2
               AND events.effective_date <= ?3
               AND access.broker = 'tinkoff'
               AND events.relation_kind != 'reversal'
               AND NOT EXISTS (
                   SELECT 1 FROM events correction
                   WHERE correction.owner = events.owner
                     AND correction.relation_target = events.id
                     AND correction.relation_kind IN ('reversal', 'replacement')
               )
             GROUP BY events.id, legs.currency
             ORDER BY events.id, legs.currency",
        )?;
        let rows = statement.query_map(params![owner.inner().to_string(), from, to], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<i64>>(7)?,
            ))
        })?;
        let mut events: Vec<DiagnosticEvent> = Vec::new();
        let mut last: Option<String> = None;
        for row in rows {
            let (id, account, kind, day, operation, source_kind, currency, amount) = row?;
            let cash = match (currency, amount) {
                (Some(currency), Some(amount)) => vec![(currency, amount)],
                _ => Vec::new(),
            };
            if last.as_deref() == Some(id.as_str()) {
                if let Some(event) = events.last_mut() {
                    event.cash.extend(cash);
                }
                continue;
            }
            events.push(DiagnosticEvent {
                account: parse_account(&account)?,
                source_operation_id: operation,
                source_kind,
                kind,
                day,
                cash,
            });
            last = Some(id);
        }
        Ok(events)
    }

    /// Security legs effective in `[from, to]`, for matching a refused row's
    /// instrument against the withdrawals the journal holds.
    pub fn diagnostic_security_legs(
        &self,
        owner: OwnerId,
        from: &str,
        to: &str,
    ) -> Result<Vec<DiagnosticSecurityLeg>, StoreError> {
        let mut statement = self.conn.prepare(
            "SELECT events.account, legs.instrument, legs.quantity, events.effective_date
             FROM events
             JOIN event_legs legs ON legs.event = events.id
             WHERE events.owner = ?1
               AND events.effective_date >= ?2
               AND events.effective_date <= ?3
               AND legs.account = events.account
               AND events.relation_kind != 'reversal'
               AND NOT EXISTS (
                   SELECT 1 FROM events correction
                   WHERE correction.owner = events.owner
                     AND correction.relation_target = events.id
                     AND correction.relation_kind IN ('reversal', 'replacement')
               )
               AND legs.kind = 'security_quantity'
               AND legs.instrument IS NOT NULL
               AND legs.quantity IS NOT NULL
             ORDER BY events.effective_date, legs.instrument",
        )?;
        let rows = statement.query_map(params![owner.inner().to_string(), from, to], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut legs = Vec::new();
        for row in rows {
            let (account, instrument, quantity, day) = row?;
            legs.push(DiagnosticSecurityLeg {
                account: parse_account(&account)?,
                instrument,
                quantity,
                day,
            });
        }
        Ok(legs)
    }

    /// The journal's cash effect per account and currency through `through`.
    ///
    /// The total is a plain sum of money-bearing legs and is not a
    /// reconciliation balance: perimeters and claims are not applied, which
    /// the command says beside the comparison.
    pub fn diagnostic_cash_totals(
        &self,
        owner: OwnerId,
        through: &str,
    ) -> Result<Vec<DiagnosticCashTotal>, StoreError> {
        let mut statement = self.conn.prepare(
            "SELECT legs.account, legs.currency, SUM(legs.amount)
             FROM events
             JOIN event_legs legs ON legs.event = events.id
             WHERE events.owner = ?1
               AND events.effective_date <= ?2
               AND legs.kind IN ('cash', 'fee', 'tax', 'principal')
               AND legs.currency IS NOT NULL
               AND events.relation_kind != 'reversal'
               AND NOT EXISTS (
                   SELECT 1 FROM events correction
                   WHERE correction.owner = events.owner
                     AND correction.relation_target = events.id
                     AND correction.relation_kind IN ('reversal', 'replacement')
               )
             GROUP BY legs.account, legs.currency
             ORDER BY legs.account, legs.currency",
        )?;
        let rows = statement.query_map(params![owner.inner().to_string(), through], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        let mut totals = Vec::new();
        for row in rows {
            let (account, currency, minor) = row?;
            totals.push(DiagnosticCashTotal {
                account: parse_account(&account)?,
                currency,
                minor,
            });
        }
        Ok(totals)
    }

    /// The owner's T-Invest account bindings, in a stable order.
    pub fn diagnostic_tinvest_bindings(
        &self,
        owner: OwnerId,
    ) -> Result<Vec<DiagnosticBinding>, StoreError> {
        let mut statement = self.conn.prepare(
            "SELECT account, broker_account
             FROM broker_account_bindings
             WHERE owner = ?1 AND broker = 'tinkoff'
             ORDER BY account",
        )?;
        let rows = statement.query_map([owner.inner().to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut bindings = Vec::new();
        for row in rows {
            let (account, broker_account) = row?;
            bindings.push(DiagnosticBinding {
                account: parse_account(&account)?,
                broker_account,
            });
        }
        Ok(bindings)
    }

    /// Every instrument's declared kind, or `None` where the directory states
    /// none. Read whole because the refusal payload names instruments by
    /// identifier and the diagnostic may meet any of them.
    pub fn diagnostic_instrument_kinds(&self) -> Result<Vec<DiagnosticInstrumentKind>, StoreError> {
        let mut statement = self.conn.prepare("SELECT id, kind FROM instruments")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })?;
        let mut kinds = Vec::new();
        for row in rows {
            let (instrument, kind) = row?;
            kinds.push(DiagnosticInstrumentKind { instrument, kind });
        }
        Ok(kinds)
    }
}

fn parse_account(raw: &str) -> Result<AccountId, StoreError> {
    Uuid::parse_str(raw)
        .map(AccountId)
        .map_err(|_| StoreError::NotFound {
            what: "account",
            id: raw.to_owned(),
        })
}
