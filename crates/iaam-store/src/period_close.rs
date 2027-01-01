//! Persistence for month-end period closes and per-account no-activity
//! confirmations (ALX-5813).

use iaam_core::contour::{ContourId, ContourVersion};
use iaam_core::ids::{AccountId, OwnerId};
use iaam_core::period_close::{ClosedPeriod, NoActivityConfirmation, Period};
use rusqlite::{OptionalExtension, params};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::{SqliteStore, StoreError};

fn parse_uuid(value: &str, field: &'static str) -> Result<Uuid, StoreError> {
    Uuid::parse_str(value).map_err(|_| StoreError::InvalidValue {
        field,
        value: value.to_owned(),
    })
}

fn parse_period(value: &str) -> Result<Period, StoreError> {
    Period::parse(value).map_err(|_| StoreError::InvalidValue {
        field: "period",
        value: value.to_owned(),
    })
}

fn parse_instant(value: &str, field: &'static str) -> Result<OffsetDateTime, StoreError> {
    OffsetDateTime::parse(value, &Rfc3339).map_err(|_| StoreError::InvalidValue {
        field,
        value: value.to_owned(),
    })
}

fn format_instant(value: OffsetDateTime, field: &'static str) -> Result<String, StoreError> {
    value
        .format(&Rfc3339)
        .map_err(|_| StoreError::InvalidValue {
            field,
            value: value.to_string(),
        })
}

impl SqliteStore {
    /// Returns the recorded closure for `(owner, contour, period)`, if any.
    pub fn get_period_close(
        &self,
        owner: OwnerId,
        contour: ContourId,
        period: Period,
    ) -> Result<Option<ClosedPeriod>, StoreError> {
        let row: Option<(u32, String, Option<String>)> = self
            .conn
            .query_row(
                "SELECT contour_version, closed_at, note
                 FROM period_closes
                 WHERE owner = ?1 AND contour = ?2 AND period = ?3",
                params![
                    owner.inner().to_string(),
                    contour.0.to_string(),
                    period.to_string()
                ],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        row.map(|(version, closed_at, note)| {
            Ok(ClosedPeriod {
                contour,
                contour_version: ContourVersion(version),
                period,
                closed_at: parse_instant(&closed_at, "closed_at")?,
                note,
            })
        })
        .transpose()
    }

    /// Lists all closed periods for `(owner, contour)`, newest period first.
    pub fn list_period_closes(
        &self,
        owner: OwnerId,
        contour: ContourId,
    ) -> Result<Vec<ClosedPeriod>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT contour_version, period, closed_at, note
             FROM period_closes
             WHERE owner = ?1 AND contour = ?2
             ORDER BY period DESC",
        )?;
        let rows = stmt.query_map(
            params![owner.inner().to_string(), contour.0.to_string()],
            |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )?;
        let mut out = Vec::new();
        for row in rows {
            let (version, period, closed_at, note) = row?;
            out.push(ClosedPeriod {
                contour,
                contour_version: ContourVersion(version),
                period: parse_period(&period)?,
                closed_at: parse_instant(&closed_at, "closed_at")?,
                note,
            });
        }
        Ok(out)
    }

    /// Records the closure of `(owner, contour, period)`.
    ///
    /// Fails with [`StoreError::Duplicate`] if the period is already closed.
    pub fn record_period_close(
        &self,
        owner: OwnerId,
        close: &ClosedPeriod,
    ) -> Result<(), StoreError> {
        let closed_at = format_instant(close.closed_at, "closed_at")?;
        let inserted = self.conn.execute(
            "INSERT OR IGNORE INTO period_closes
                (owner, contour, contour_version, period, closed_at, note)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                owner.inner().to_string(),
                close.contour.0.to_string(),
                close.contour_version.0,
                close.period.to_string(),
                closed_at,
                close.note,
            ],
        )?;
        if inserted == 0 {
            return Err(StoreError::AlreadyExists {
                what: "period close",
            });
        }
        Ok(())
    }

    /// Lists all no-activity confirmations for `(owner, contour, period)`.
    pub fn list_no_activity_confirmations(
        &self,
        owner: OwnerId,
        contour: ContourId,
        period: Period,
    ) -> Result<Vec<NoActivityConfirmation>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT account, recorded_at, note
             FROM period_no_activity_confirmations
             WHERE owner = ?1 AND contour = ?2 AND period = ?3
             ORDER BY account ASC",
        )?;
        let rows = stmt.query_map(
            params![
                owner.inner().to_string(),
                contour.0.to_string(),
                period.to_string()
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )?;
        let mut out = Vec::new();
        for row in rows {
            let (account, recorded_at, note) = row?;
            out.push(NoActivityConfirmation {
                contour,
                account: AccountId(parse_uuid(&account, "account")?),
                period,
                recorded_at: parse_instant(&recorded_at, "recorded_at")?,
                note,
            });
        }
        Ok(out)
    }

    /// Records or updates a no-activity confirmation for `(owner, contour, account, period)`.
    pub fn record_no_activity_confirmation(
        &self,
        owner: OwnerId,
        confirmation: &NoActivityConfirmation,
    ) -> Result<(), StoreError> {
        let recorded_at = format_instant(confirmation.recorded_at, "recorded_at")?;
        self.conn.execute(
            "INSERT INTO period_no_activity_confirmations
                (owner, contour, account, period, recorded_at, note)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (owner, contour, account, period) DO UPDATE SET
                 recorded_at = excluded.recorded_at,
                 note = excluded.note",
            params![
                owner.inner().to_string(),
                confirmation.contour.0.to_string(),
                confirmation.account.inner().to_string(),
                confirmation.period.to_string(),
                recorded_at,
                confirmation.note,
            ],
        )?;
        Ok(())
    }

    /// Atomically checks that `(owner, contour, period)` is not closed and
    /// records or updates a no-activity confirmation inside `BEGIN IMMEDIATE`
    /// (ALX-5813).
    pub fn record_no_activity_confirmation_if_open(
        &mut self,
        owner: OwnerId,
        confirmation: &NoActivityConfirmation,
    ) -> Result<(), StoreError> {
        self.with_immediate_transaction(std::convert::identity, |tx| {
            if tx
                .get_period_close(owner, confirmation.contour, confirmation.period)?
                .is_some()
            {
                return Err(StoreError::AlreadyExists {
                    what: "period close",
                });
            }
            tx.record_no_activity_confirmation(owner, confirmation)
        })
    }

    /// Atomically checks that `(owner, contour, period)` is not closed and
    /// deletes a no-activity confirmation inside `BEGIN IMMEDIATE` (ALX-5813).
    pub fn delete_no_activity_confirmation_if_open(
        &mut self,
        owner: OwnerId,
        contour: ContourId,
        account: AccountId,
        period: Period,
    ) -> Result<bool, StoreError> {
        self.with_immediate_transaction(std::convert::identity, |tx| {
            if tx.get_period_close(owner, contour, period)?.is_some() {
                return Err(StoreError::AlreadyExists {
                    what: "period close",
                });
            }
            tx.delete_no_activity_confirmation(owner, contour, account, period)
        })
    }

    /// Revokes a no-activity confirmation for `(owner, contour, account, period)`.
    ///
    /// Returns `true` if a row existed and was deleted.
    pub fn delete_no_activity_confirmation(
        &self,
        owner: OwnerId,
        contour: ContourId,
        account: AccountId,
        period: Period,
    ) -> Result<bool, StoreError> {
        let deleted = self.conn.execute(
            "DELETE FROM period_no_activity_confirmations
             WHERE owner = ?1 AND contour = ?2 AND account = ?3 AND period = ?4",
            params![
                owner.inner().to_string(),
                contour.0.to_string(),
                account.inner().to_string(),
                period.to_string()
            ],
        )?;
        Ok(deleted > 0)
    }
}
