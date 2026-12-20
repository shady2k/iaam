//! Storage for market observations and atomic publication of series.
//!
//! The store is unaware of source formats. It accepts its own string table
//! rows; source observation conversion is performed at the application boundary.
//! of the application.

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use time::format_description::well_known::{Iso8601, Rfc3339};
use time::{Date, OffsetDateTime, UtcOffset};
use uuid::Uuid;

use crate::{SqliteStore, StoreError, now};

/// Unit of completeness: source, dataset, and specific series.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeriesKey {
    pub source_id: String,
    pub dataset: String,
    pub series_key: String,
}

/// Price table row. All source values remain strings until the application
/// boundary, so the store does not depend on the source format crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriceRow {
    pub instrument_id: String,
    pub board: String,
    pub session: i64,
    pub trade_date: String,
    pub kind: String,
    pub observed_at: String,
    pub price: String,
    pub currency: String,
    /// Quote basis code. Stored as a string, like all other source values,
    /// so the store does not depend on the source format crate.
    pub quotation_basis: String,
    /// Indicator specifying how the basis was derived.
    pub basis_evidence: String,
    pub executability: String,
}

/// Accrued coupon income observation row. Values are strings, as everywhere else in the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccruedInterestRow {
    pub instrument_id: String,
    pub board: String,
    pub session: i64,
    pub trade_date: String,
    pub observed_at: String,
    /// Per security.
    pub per_unit: String,
    pub currency: String,
}

/// Venue and session used to select a price row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriceVenue {
    pub board: String,
    pub session: i64,
}

/// Trading-series window and knowledge coordinate for reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarketWindow<'a> {
    pub from: &'a str,
    pub to: &'a str,
    pub knowledge_as_of: &'a str,
}

/// Foreign-exchange rates table row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FxRow {
    pub from_code: String,
    pub to_code: String,
    pub trade_date: String,
    pub observed_at: String,
    pub nominal: u32,
    pub value: String,
    pub unit_rate: String,
}

/// Key interest rate table row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRateRow {
    pub trade_date: String,
    pub observed_at: String,
    pub rate: String,
}

/// Run holding a lease on one series.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunHandle {
    pub id: String,
    pub lease_token: String,
    pub series: SeriesKey,
}

/// Actual covered range reported by the completed run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Coverage {
    pub from: Date,
    pub to: Date,
}

/// Name used by the application layer to designate the observations API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    Succeeded,
    Partial { reason: String },
    Failed { reason: String },
}

/// Name used by the application layer for the observations API.
///
/// As with the other `iaam-store` domain modules, the implementation lives on
/// `SqliteStore`: this preserves one transaction and one connection.
pub type MarketStore = SqliteStore;

type RunRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
);

impl SqliteStore {
    /// Acquire a series lease and create an unfinished run.
    ///
    /// Expired `running` runs are moved to `failed` in the same
    /// transaction. They cannot be deleted: an external key references their observation
    /// rows, and the run history must be preserved.
    pub fn begin_run(
        &mut self,
        series: SeriesKey,
        requested_from: Date,
        requested_to: Date,
        lease_expires_at: OffsetDateTime,
    ) -> Result<RunHandle, StoreError> {
        if requested_to < requested_from {
            return Err(StoreError::InvalidValue {
                field: "requested_to",
                value: requested_to.to_string(),
            });
        }
        if lease_expires_at <= OffsetDateTime::now_utc() {
            return Err(StoreError::LeaseExpired);
        }

        let transaction = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now();
        transaction.execute(
            "UPDATE sync_runs
             SET status = 'failed', finished_at = ?1,
                 page_errors = '[\"lease_expired\"]',
                 lease_token = NULL, lease_expires_at = NULL
             WHERE status = 'running'
               AND lease_expires_at IS NOT NULL
               AND lease_expires_at <= ?1",
            [&now],
        )?;

        let active: Option<(String, String)> = transaction
            .query_row(
                "SELECT id, lease_expires_at FROM sync_runs
                 WHERE source_id = ?1 AND dataset = ?2 AND series_key = ?3
                   AND status = 'running'",
                params![&series.source_id, &series.dataset, &series.series_key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((_, expires)) = active {
            // Every running row the statement above kept has an expiry: the
            // expired ones were closed at the top of this transaction.
            return Err(StoreError::LeaseHeld {
                source_id: series.source_id,
                dataset: series.dataset,
                series_key: series.series_key,
                lease_expires_at: OffsetDateTime::parse(&expires, &Rfc3339).map_err(|_| {
                    StoreError::InvalidValue {
                        field: "lease_expires_at",
                        value: expires,
                    }
                })?,
            });
        }

        let run = RunHandle {
            id: Uuid::new_v4().to_string(),
            lease_token: Uuid::new_v4().to_string(),
            series,
        };
        let expires = format_datetime(lease_expires_at)?;
        transaction.execute(
            "INSERT INTO sync_runs
                 (id, source_id, dataset, series_key, status,
                  requested_from, requested_to, started_at,
                  lease_token, lease_expires_at)
             VALUES (?1, ?2, ?3, ?4, 'running', ?5, ?6, ?7, ?8, ?9)",
            params![
                &run.id,
                &run.series.source_id,
                &run.series.dataset,
                &run.series.series_key,
                format_date(requested_from),
                format_date(requested_to),
                &now,
                &run.lease_token,
                expires,
            ],
        )?;
        transaction.commit()?;
        Ok(run)
    }

    /// Write a price page to an unfinished run, inside the caller's
    /// transaction.
    ///
    /// ADR 0042 point 1: a series' publication is one transaction — prices,
    /// accrued interest and the run's completion — opened by the caller after
    /// the network. There is deliberately no variant that opens its own: this
    /// process keeps a second connection to the same file for market reads, and
    /// a page method that committed there would be a second way to publish,
    /// leaving a kill between the pages with observations no reader can see and
    /// no completed run that names them. Called with no transaction open it
    /// refuses, naming itself (`StoreError::NoTransaction`).
    pub fn record_prices_within(
        &mut self,
        run: &RunHandle,
        raw_hash: &str,
        observations: &[PriceRow],
    ) -> Result<usize, StoreError> {
        self.require_transaction("record_prices_within")?;
        ensure_run(&self.conn, run)?;
        for observation in observations {
            self.conn.execute(
                "INSERT INTO price_observations
                     (instrument_id, board, session, trade_date, kind, source_id,
                      observed_at, price, currency, quotation_basis, basis_evidence,
                      executability, raw_hash, sync_run_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![
                    &observation.instrument_id,
                    &observation.board,
                    observation.session,
                    &observation.trade_date,
                    &observation.kind,
                    &run.series.source_id,
                    &observation.observed_at,
                    &observation.price,
                    &observation.currency,
                    &observation.quotation_basis,
                    &observation.basis_evidence,
                    &observation.executability,
                    raw_hash,
                    &run.id,
                ],
            )?;
            #[cfg(any(test, feature = "test-support"))]
            crate::fault::write_completed();
        }
        record_page(&self.conn, run, observations.len())
    }

    /// Write an accrued-interest observation page to an unfinished run, inside
    /// the caller's transaction.
    pub fn record_accrued_interest_within(
        &mut self,
        run: &RunHandle,
        raw_hash: &str,
        observations: &[AccruedInterestRow],
    ) -> Result<usize, StoreError> {
        self.require_transaction("record_accrued_interest_within")?;
        ensure_run(&self.conn, run)?;
        for observation in observations {
            self.conn.execute(
                "INSERT INTO accrued_interest_observations
                     (instrument_id, board, session, trade_date, source_id,
                      observed_at, per_unit, currency, raw_hash, sync_run_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    &observation.instrument_id,
                    &observation.board,
                    observation.session,
                    &observation.trade_date,
                    &run.series.source_id,
                    &observation.observed_at,
                    &observation.per_unit,
                    &observation.currency,
                    raw_hash,
                    &run.id,
                ],
            )?;
            #[cfg(any(test, feature = "test-support"))]
            crate::fault::write_completed();
        }
        record_page(&self.conn, run, observations.len())
    }

    /// Write an FX rate page to an unfinished run, inside the caller's
    /// transaction.
    pub fn record_fx_within(
        &mut self,
        run: &RunHandle,
        raw_hash: &str,
        observations: &[FxRow],
    ) -> Result<usize, StoreError> {
        self.require_transaction("record_fx_within")?;
        ensure_run(&self.conn, run)?;
        for observation in observations {
            self.conn.execute(
                "INSERT INTO fx_observations
                     (from_code, to_code, trade_date, source_id, observed_at,
                      nominal, value, unit_rate, raw_hash, sync_run_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    &observation.from_code,
                    &observation.to_code,
                    &observation.trade_date,
                    &run.series.source_id,
                    &observation.observed_at,
                    i64::from(observation.nominal),
                    &observation.value,
                    &observation.unit_rate,
                    raw_hash,
                    &run.id,
                ],
            )?;
            #[cfg(any(test, feature = "test-support"))]
            crate::fault::write_completed();
        }
        record_page(&self.conn, run, observations.len())
    }

    /// Write a key rate page to an unfinished run, inside the caller's
    /// transaction.
    pub fn record_key_rate_within(
        &mut self,
        run: &RunHandle,
        raw_hash: &str,
        observations: &[KeyRateRow],
    ) -> Result<usize, StoreError> {
        self.require_transaction("record_key_rate_within")?;
        ensure_run(&self.conn, run)?;
        for observation in observations {
            self.conn.execute(
                "INSERT INTO key_rate_observations
                     (trade_date, source_id, observed_at, rate, raw_hash, sync_run_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    &observation.trade_date,
                    &run.series.source_id,
                    &observation.observed_at,
                    &observation.rate,
                    raw_hash,
                    &run.id,
                ],
            )?;
            #[cfg(any(test, feature = "test-support"))]
            crate::fault::write_completed();
        }
        record_page(&self.conn, run, observations.len())
    }

    /// Complete the run and, only on success, advance the completeness
    /// boundary — inside the caller's transaction, so the observations the
    /// boundary speaks for become visible only together with it.
    pub fn finish_run_within(
        &mut self,
        run: &RunHandle,
        outcome: RunOutcome,
        coverage: Option<Coverage>,
    ) -> Result<(), StoreError> {
        self.require_transaction("finish_run_within")?;
        let (requested_from, requested_to) = ensure_run(&self.conn, run)?;
        let coverage = coverage.unwrap_or(Coverage {
            from: requested_from,
            to: requested_to,
        });
        if coverage.to < coverage.from {
            return Err(StoreError::InvalidValue {
                field: "covered_to",
                value: coverage.to.to_string(),
            });
        }

        let (status, page_errors, publish) = match outcome {
            RunOutcome::Succeeded => ("succeeded", String::from("[]"), true),
            RunOutcome::Partial { reason } => (
                "partial",
                serde_json::to_string(&[reason]).map_err(StoreError::EventEncode)?,
                false,
            ),
            RunOutcome::Failed { reason } => (
                "failed",
                serde_json::to_string(&[reason]).map_err(StoreError::EventEncode)?,
                false,
            ),
        };
        let changed = self.conn.execute(
            "UPDATE sync_runs
             SET status = ?1, covered_from = ?2, covered_to = ?3,
                 page_errors = ?4, finished_at = ?5,
                 lease_token = NULL, lease_expires_at = NULL
             WHERE id = ?6 AND status = 'running'",
            params![
                status,
                format_date(coverage.from),
                format_date(coverage.to),
                page_errors,
                now(),
                &run.id,
            ],
        )?;
        if changed != 1 {
            return Err(StoreError::RunNotFound);
        }
        if publish {
            let complete = format_date(coverage.to);
            self.conn.execute(
                "INSERT INTO series_completeness
                     (source_id, dataset, series_key, complete_through,
                      updated_at, last_successful_run)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (source_id, dataset, series_key) DO UPDATE SET
                     complete_through = CASE
                         WHEN series_completeness.complete_through IS NULL
                              OR excluded.complete_through > series_completeness.complete_through
                         THEN excluded.complete_through
                         ELSE series_completeness.complete_through
                     END,
                     updated_at = excluded.updated_at,
                     last_successful_run = excluded.last_successful_run",
                params![
                    &run.series.source_id,
                    &run.series.dataset,
                    &run.series.series_key,
                    complete,
                    now(),
                    &run.id,
                ],
            )?;
        }
        Ok(())
    }

    /// Return the series' full-publication boundary.
    pub fn complete_through(&self, series: &SeriesKey) -> Result<Option<Date>, StoreError> {
        let value: Option<String> = self
            .conn
            .query_row(
                "SELECT complete_through FROM series_completeness
                 WHERE source_id = ?1 AND dataset = ?2 AND series_key = ?3",
                params![&series.source_id, &series.dataset, &series.series_key],
                |row| row.get(0),
            )
            .optional()?;
        value.map_or(Ok(None), |date| parse_date(&date).map(Some))
    }

    /// Return the boundary published no later than the knowledge time.
    pub fn complete_through_at_or_before(
        &self,
        series: &SeriesKey,
        knowledge_as_of: &str,
    ) -> Result<Option<Date>, StoreError> {
        let value: Option<String> = self
            .conn
            .query_row(
                "SELECT complete_through FROM series_completeness
                 WHERE source_id = ?1 AND dataset = ?2 AND series_key = ?3
                   AND updated_at <= ?4",
                params![
                    &series.source_id,
                    &series.dataset,
                    &series.series_key,
                    knowledge_as_of,
                ],
                |row| row.get(0),
            )
            .optional()?;
        value.map_or(Ok(None), |date| parse_date(&date).map(Some))
    }

    /// Return the latest published observation by trading date and knowledge time.
    pub fn prices_at_or_before(
        &self,
        instrument_id: &str,
        venue: &PriceVenue,
        as_of: &str,
        knowledge_as_of: &str,
    ) -> Result<Option<PriceRow>, StoreError> {
        self.conn
            .query_row(
                "SELECT p.instrument_id, p.board, p.session, p.trade_date,
                        p.kind, p.observed_at, p.price, p.currency,
                        p.quotation_basis, p.basis_evidence, p.executability
                 FROM price_observations AS p
                 JOIN sync_runs AS r ON r.id = p.sync_run_id
                 WHERE p.instrument_id = ?1
                   AND p.board = ?2
                   AND p.session = ?3
                   AND p.trade_date <= ?4
                   AND p.observed_at <= ?5
                   AND r.status = 'succeeded'
                 ORDER BY p.trade_date DESC, p.observed_at DESC
                 LIMIT 1",
                params![
                    instrument_id,
                    &venue.board,
                    venue.session,
                    as_of,
                    knowledge_as_of
                ],
                |row| {
                    Ok(PriceRow {
                        instrument_id: row.get(0)?,
                        board: row.get(1)?,
                        session: row.get(2)?,
                        trade_date: row.get(3)?,
                        kind: row.get(4)?,
                        observed_at: row.get(5)?,
                        price: row.get(6)?,
                        currency: row.get(7)?,
                        quotation_basis: row.get(8)?,
                        basis_evidence: row.get(9)?,
                        executability: row.get(10)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Return the latest published accrued-interest observation by trading date and knowledge time.
    pub fn accrued_interest_at_or_before(
        &self,
        instrument_id: &str,
        venue: &PriceVenue,
        as_of: &str,
        knowledge_as_of: &str,
    ) -> Result<Option<AccruedInterestRow>, StoreError> {
        self.conn
            .query_row(
                "SELECT a.instrument_id, a.board, a.session, a.trade_date,
                        a.observed_at, a.per_unit, a.currency
                 FROM accrued_interest_observations AS a
                 JOIN sync_runs AS r ON r.id = a.sync_run_id
                 WHERE a.instrument_id = ?1
                   AND a.board = ?2
                   AND a.session = ?3
                   AND a.trade_date <= ?4
                   AND a.observed_at <= ?5
                   AND r.status = 'succeeded'
                 ORDER BY a.trade_date DESC, a.observed_at DESC
                 LIMIT 1",
                params![
                    instrument_id,
                    &venue.board,
                    venue.session,
                    as_of,
                    knowledge_as_of,
                ],
                |row| {
                    Ok(AccruedInterestRow {
                        instrument_id: row.get(0)?,
                        board: row.get(1)?,
                        session: row.get(2)?,
                        trade_date: row.get(3)?,
                        observed_at: row.get(4)?,
                        per_unit: row.get(5)?,
                        currency: row.get(6)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Return all published accrued-interest observations for one instrument in
    /// the trading-date window as of `knowledge_as_of`, ordered from oldest to
    /// newest `observed_at` so callers folding into a map keyed by
    /// `(venue, trade_date)` keep the latest known reading for each date.
    pub fn accrued_interest_for_instrument_between(
        &self,
        instrument_id: &str,
        window: MarketWindow<'_>,
    ) -> Result<Vec<AccruedInterestRow>, StoreError> {
        let mut statement = self.conn.prepare(
            "SELECT a.instrument_id, a.board, a.session, a.trade_date,
                    a.observed_at, a.per_unit, a.currency
             FROM accrued_interest_observations AS a
             JOIN sync_runs AS r ON r.id = a.sync_run_id
             WHERE a.instrument_id = ?1
               AND a.trade_date >= ?2
               AND a.trade_date <= ?3
               AND a.observed_at <= ?4
               AND r.status = 'succeeded'
             ORDER BY a.board ASC, a.session ASC, a.trade_date ASC, a.observed_at ASC",
        )?;
        let rows = statement
            .query_map(
                params![
                    instrument_id,
                    window.from,
                    window.to,
                    window.knowledge_as_of,
                ],
                |row| {
                    Ok(AccruedInterestRow {
                        instrument_id: row.get(0)?,
                        board: row.get(1)?,
                        session: row.get(2)?,
                        trade_date: row.get(3)?,
                        observed_at: row.get(4)?,
                        per_unit: row.get(5)?,
                        currency: row.get(6)?,
                    })
                },
            )?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }
    /// Return all published instrument price observations in the range
    /// as of the knowledge time, without selecting a venue in advance.
    ///
    /// Venue and session are not specified: which one to use is a decision
    /// of valuation policy (E3.3), not of the query. The source and set
    /// remain parameters: hard-coding them would mean creating a second source
    /// Silently make prices invisible.
    pub fn prices_for_instrument_between(
        &self,
        source_id: &str,
        dataset: &str,
        instrument_id: &str,
        window: MarketWindow<'_>,
    ) -> Result<Vec<PriceRow>, StoreError> {
        let mut statement = self.conn.prepare(
            "SELECT p.instrument_id, p.board, p.session, p.trade_date,
                    p.kind, p.observed_at, p.price, p.currency,
                    p.quotation_basis, p.basis_evidence, p.executability
             FROM price_observations AS p
             JOIN sync_runs AS r ON r.id = p.sync_run_id
             WHERE p.source_id = ?1
               AND r.source_id = ?1
               AND r.dataset = ?2
               AND p.instrument_id = ?3
               AND p.trade_date BETWEEN ?4 AND ?5
               AND p.observed_at <= ?6
               AND r.status = 'succeeded'
             ORDER BY p.trade_date, p.observed_at, p.board, p.session, p.kind",
        )?;
        let rows = statement.query_map(
            params![
                source_id,
                dataset,
                instrument_id,
                window.from,
                window.to,
                window.knowledge_as_of,
            ],
            |row| {
                Ok(PriceRow {
                    instrument_id: row.get(0)?,
                    board: row.get(1)?,
                    session: row.get(2)?,
                    trade_date: row.get(3)?,
                    kind: row.get(4)?,
                    observed_at: row.get(5)?,
                    price: row.get(6)?,
                    currency: row.get(7)?,
                    quotation_basis: row.get(8)?,
                    basis_evidence: row.get(9)?,
                    executability: row.get(10)?,
                })
            },
        )?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Return published price observations within the range as of the time of knowledge.
    pub fn prices_between(
        &self,
        series: &SeriesKey,
        instrument_id: &str,
        venue: &PriceVenue,
        window: MarketWindow<'_>,
    ) -> Result<Vec<PriceRow>, StoreError> {
        self.published_prices_between(
            (series, &series.series_key),
            instrument_id,
            venue,
            window,
            None,
        )
    }

    /// Read a session and its coverage from the same snapshot, including runs
    /// recorded under the older session-specific key.
    ///
    /// A published price anywhere in a run confirms that run's boundary for
    /// its session, even when no price falls inside the requested dates.
    pub fn price_series_between(
        &self,
        series: &SeriesKey,
        legacy_series_key: &str,
        instrument_id: &str,
        venue: &PriceVenue,
        window: MarketWindow<'_>,
    ) -> Result<(Vec<PriceRow>, Option<Date>), StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let complete_through: Option<String> = tx.query_row(
            "SELECT MAX(r.covered_to)
             FROM price_observations AS p
             JOIN sync_runs AS r ON r.id = p.sync_run_id
             WHERE p.source_id = ?1 AND r.source_id = ?1 AND r.dataset = ?2
               AND r.series_key IN (?3, ?4)
               AND p.instrument_id = ?5 AND p.board = ?6 AND p.session = ?7
               AND rtrim(p.observed_at, 'Z') <= rtrim(?8, 'Z')
               AND rtrim(r.finished_at, 'Z') <= rtrim(?8, 'Z')
               AND r.status = 'succeeded'",
            params![
                &series.source_id,
                &series.dataset,
                &series.series_key,
                legacy_series_key,
                instrument_id,
                &venue.board,
                venue.session,
                window.knowledge_as_of,
            ],
            |row| row.get(0),
        )?;
        let rows = self.published_prices_between(
            (series, legacy_series_key),
            instrument_id,
            venue,
            window,
            Some(window.knowledge_as_of),
        )?;
        tx.commit()?;
        Ok((
            rows,
            complete_through.as_deref().map(parse_date).transpose()?,
        ))
    }

    fn published_prices_between(
        &self,
        (series, alternate_series_key): (&SeriesKey, &str),
        instrument_id: &str,
        venue: &PriceVenue,
        window: MarketWindow<'_>,
        finished_as_of: Option<&str>,
    ) -> Result<Vec<PriceRow>, StoreError> {
        let mut statement = self.conn.prepare(
            "SELECT p.instrument_id, p.board, p.session, p.trade_date,
                    p.kind, p.observed_at, p.price, p.currency,
                    p.quotation_basis, p.basis_evidence, p.executability
             FROM price_observations AS p
             JOIN sync_runs AS r ON r.id = p.sync_run_id
             WHERE p.source_id = ?1
               AND r.source_id = ?1
               AND r.dataset = ?2
               AND r.series_key IN (?3, ?4)
               AND p.instrument_id = ?5
               AND p.board = ?6
               AND p.session = ?7
               AND p.trade_date BETWEEN ?8 AND ?9
               AND rtrim(p.observed_at, 'Z') <= rtrim(?10, 'Z')
               AND (?11 IS NULL OR rtrim(r.finished_at, 'Z') <= rtrim(?11, 'Z'))
               AND r.status = 'succeeded'
             ORDER BY p.trade_date, p.observed_at, p.kind",
        )?;
        let rows = statement.query_map(
            params![
                &series.source_id,
                &series.dataset,
                &series.series_key,
                alternate_series_key,
                instrument_id,
                &venue.board,
                venue.session,
                window.from,
                window.to,
                window.knowledge_as_of,
                finished_as_of,
            ],
            |row| {
                Ok(PriceRow {
                    instrument_id: row.get(0)?,
                    board: row.get(1)?,
                    session: row.get(2)?,
                    trade_date: row.get(3)?,
                    kind: row.get(4)?,
                    observed_at: row.get(5)?,
                    price: row.get(6)?,
                    currency: row.get(7)?,
                    quotation_basis: row.get(8)?,
                    basis_evidence: row.get(9)?,
                    executability: row.get(10)?,
                })
            },
        )?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Return published exchange-rate observations for one pair within the range, as of the time of
    /// knowledge.
    ///
    /// The pair names its rows: `fx_observations` carries both codes, while the run they belong to
    /// names the request that fetched them. The CBR daily file publishes every pair at once, so the
    /// run's series key does not decide which rows are the pair's and is not read here.
    /// Dropping the UTC suffix orders a whole second before its fractional observations.
    ///
    /// A rate is known once the run that fetched it finished, so the boundary is the run's own
    /// `finished_at`, not the moment its answer was observed: a slice of the past must not answer
    /// with a rate the source had not published yet, and [`Self::fx_complete_through_at_or_before`]
    /// reads the same boundary.
    pub fn fx_between(
        &self,
        source_id: &str,
        dataset: &str,
        from_code: &str,
        to_code: &str,
        window: MarketWindow<'_>,
    ) -> Result<Vec<FxRow>, StoreError> {
        let mut statement = self.conn.prepare(
            "SELECT f.from_code, f.to_code, f.trade_date, f.observed_at,
                    f.nominal, f.value, f.unit_rate
             FROM fx_observations AS f
             JOIN sync_runs AS r ON r.id = f.sync_run_id
             WHERE f.source_id = ?1
               AND r.source_id = ?1
               AND r.dataset = ?2
               AND f.from_code = ?3
               AND f.to_code = ?4
               AND f.trade_date BETWEEN ?5 AND ?6
               AND rtrim(f.observed_at, 'Z') <= rtrim(?7, 'Z')
               AND rtrim(r.finished_at, 'Z') <= rtrim(?7, 'Z')
               AND r.status = 'succeeded'
               AND (r.source_id <> 'cbr' OR f.to_code = 'RUB')
             ORDER BY f.trade_date, rtrim(f.observed_at, 'Z')",
        )?;
        let rows = statement.query_map(
            params![
                source_id,
                dataset,
                from_code,
                to_code,
                window.from,
                window.to,
                window.knowledge_as_of,
            ],
            |row| {
                Ok(FxRow {
                    from_code: row.get(0)?,
                    to_code: row.get(1)?,
                    trade_date: row.get(2)?,
                    observed_at: row.get(3)?,
                    nominal: row.get(4)?,
                    value: row.get(5)?,
                    unit_rate: row.get(6)?,
                })
            },
        )?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Whether `day` may borrow the pair's rate of `rate_date`: the source
    /// itself published nothing for that pair between them.
    ///
    /// Three things must hold, and none of them is a weekday (ALX-2970). The
    /// pair's rate on `rate_date` is published by a successful run, that run
    /// belongs to the `series` the pair is read from, and every day after
    /// `rate_date` up to `day` lies inside the coverage of a successful run of
    /// one of the pair's series.
    ///
    /// The coverage is tied to the series rather than to the pair, because one
    /// CBR file answers for every pair it lists: the daily sheet carries all its
    /// currencies, and the metals file carries gold. A run that settles a
    /// weekend therefore publishes no row of its own and still says what the
    /// source published on those days — requiring the run to have written the
    /// pair would leave every day it only settled uncovered.
    ///
    /// A pair is read from more than one series, and both are asked. The daily
    /// sheet publishes a pair for the days it covers; a dynamic read
    /// (`XML_dynamic`) writes the pair's own series for a range the daily
    /// request never reached, which is how history older than the queue's
    /// window arrives. Accepting only one of the two would leave that history
    /// without a carried rate on its weekends.
    ///
    /// A day inside the interval whose own sheet does not carry the pair is not
    /// carried over: the source published something for that day and left the
    /// pair out, so its absence is an answer, not a silence.
    ///
    /// The coverages are merged instead of being required to be one run's. The
    /// queue asks the CBR's daily sheet one day at a time, so the run that
    /// carries Friday's rate covers Friday alone and the run that settles the
    /// weekend is a later, wider one; demanding a single wide run would leave
    /// every weekend uncovered in the ordinary cycle.
    ///
    /// A run of the daily series from before the revised parser (`daily`) is
    /// never evidence: that parser dropped the weekend effective dates, so its
    /// coverage cannot say what the source published on them.
    pub fn cbr_carry_evidenced(
        &self,
        pair: (&str, &str),
        series: (&str, Option<&str>),
        rate_date: Date,
        day: Date,
        knowledge: &str,
    ) -> Result<bool, StoreError> {
        if day <= rate_date {
            return Ok(false);
        }
        let (from_code, to_code) = pair;
        let (first, second) = series;
        let published: i64 = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM fx_observations f
             JOIN sync_runs r ON r.id = f.sync_run_id
             WHERE r.source_id = 'cbr' AND r.dataset = 'fx' AND r.status = 'succeeded'
               AND (r.series_key = ?5 OR r.series_key = ?6)
               AND f.from_code = ?1 AND f.to_code = ?2 AND f.trade_date = ?3
               AND rtrim(f.observed_at, 'Z') <= rtrim(?4, 'Z')
               AND rtrim(r.finished_at, 'Z') <= rtrim(?4, 'Z'))",
            params![
                from_code,
                to_code,
                format_date(rate_date),
                knowledge,
                first,
                second.unwrap_or(first)
            ],
            |row| row.get(0),
        )?;
        if published == 0 {
            return Ok(false);
        }
        let mut statement = self.conn.prepare(
            "SELECT r.covered_from, r.covered_to FROM sync_runs r
             WHERE r.source_id = 'cbr' AND r.dataset = 'fx' AND r.status = 'succeeded'
               AND (r.series_key = ?4 OR r.series_key = ?5)
               AND r.covered_from IS NOT NULL AND r.covered_to IS NOT NULL
               AND rtrim(r.finished_at, 'Z') <= rtrim(?1, 'Z')
               AND NOT EXISTS (
                   SELECT 1 FROM fx_observations f
                   JOIN sync_runs fr ON fr.id = f.sync_run_id
                   WHERE f.source_id = 'cbr' AND fr.dataset = 'fx' AND fr.status = 'succeeded'
                     AND (fr.series_key = ?4 OR fr.series_key = ?5)
                     AND f.trade_date > ?6 AND f.trade_date <= ?7
                     AND NOT (f.from_code = ?2 AND f.to_code = ?3))
             ORDER BY r.covered_from",
        )?;
        let mut intervals = statement.query(params![
            knowledge,
            from_code,
            to_code,
            first,
            second.unwrap_or(first),
            format_date(rate_date),
            format_date(day)
        ])?;
        let mut covered_through = rate_date;
        while let Some(interval) = intervals.next()? {
            let from = parse_date(&interval.get::<_, String>(0)?)?;
            let to = parse_date(&interval.get::<_, String>(1)?)?;
            // Sorted by start: an interval that begins after the covered span
            // ends leaves a day nobody published, and every later one begins
            // even further away.
            if from > covered_through && covered_through.next_day() != Some(from) {
                break;
            }
            if to > covered_through {
                covered_through = to;
            }
            if covered_through >= day {
                return Ok(true);
            }
        }
        Ok(covered_through >= day)
    }

    /// Return the contiguous FX coverage starting at the requested date, as of
    /// the time of knowledge.
    ///
    /// The span a CBR run answered completes its series, not just the days that
    /// carried a row: the daily sheet answers for every currency it lists and a
    /// weekend has no row for any of them. That is why the daily sheet
    /// completes a pair only where the series holds an observation of it and
    /// the pair is quoted in rubles; a pair's own series completes only itself
    /// and only where the run published a row of it. The legacy
    /// weekend-filtered `daily` series keeps proving its own dates alone, so
    /// nothing it dropped becomes complete.
    ///
    /// `source_id` other than `cbr` has no coverage here: the function reads
    /// the CBR's series, and an inbound caller of another source gets `None`.
    pub fn fx_complete_through_at_or_before(
        &self,
        source_id: &str,
        dataset: &str,
        pair: (&str, &str),
        from: Date,
        knowledge_as_of: &str,
    ) -> Result<Option<Date>, StoreError> {
        let (from_code, to_code) = pair;
        // A range source answers for every day it covered, including the days
        // it published no row for: a weekend carries no sheet of its own and
        // still lies inside the span the source answered for. That is the daily
        // sheet, which carries every currency it lists, and the pair's own
        // series; a run of the legacy weekend-filtered parser (`daily`) keeps
        // proving only its own observation dates. Without this, a run that
        // settled a weekend published no row and the boundary stopped before it,
        // although the source had answered through it (iaam-1rr51.6).
        let mut statement = self.conn.prepare(
            "SELECT DISTINCT first_day, last_day FROM (
                 -- The daily sheet answers for every currency it lists, so its
                 -- coverage completes a pair only when the pair is quoted in
                 -- rubles and the series holds an observation of it: the sheet
                 -- that never mentioned the pair says nothing about it.
                 SELECT r.covered_from AS first_day, r.covered_to AS last_day
                 FROM sync_runs AS r
                 WHERE r.source_id = 'cbr' AND r.dataset = ?2 AND r.status = 'succeeded'
                   AND rtrim(r.finished_at, 'Z') <= rtrim(?5, 'Z')
                   AND r.covered_from IS NOT NULL AND r.covered_to IS NOT NULL
                   AND ?4 = 'RUB'
                   AND r.series_key = 'daily-verified-v2'
                   AND EXISTS (SELECT 1 FROM fx_observations AS f
                               JOIN sync_runs AS fr ON fr.id = f.sync_run_id
                               WHERE fr.source_id = 'cbr' AND fr.dataset = 'fx'
                                 AND fr.status = 'succeeded'
                                 AND fr.series_key IN ('daily', 'daily-verified-v2')
                                 AND f.from_code = ?3 AND f.to_code = ?4
                                 AND f.trade_date <= r.covered_to
                                 AND rtrim(f.observed_at, 'Z') <= rtrim(?5, 'Z'))
                 UNION
                 -- A pair's own series answers for that pair alone. A run that
                 -- answered a range without publishing a row of it proves
                 -- nothing about the pair, so one row inside the span is
                 -- required.
                 SELECT r.covered_from AS first_day, r.covered_to AS last_day
                 FROM sync_runs AS r
                 WHERE r.source_id = 'cbr' AND r.dataset = ?2 AND r.status = 'succeeded'
                   AND rtrim(r.finished_at, 'Z') <= rtrim(?5, 'Z')
                   AND r.covered_from IS NOT NULL AND r.covered_to IS NOT NULL
                   AND r.series_key = ?3 || ':' || ?4
                   AND EXISTS (SELECT 1 FROM fx_observations AS f
                               WHERE f.sync_run_id = r.id
                                 AND f.from_code = ?3 AND f.to_code = ?4
                                 AND f.trade_date BETWEEN r.covered_from AND r.covered_to)
                 UNION
                 SELECT f.trade_date AS first_day, f.trade_date AS last_day
                 FROM fx_observations AS f
                 JOIN sync_runs AS r ON r.id = f.sync_run_id
                 WHERE f.source_id = ?1 AND r.source_id = ?1 AND r.dataset = ?2
                   AND f.from_code = ?3 AND f.to_code = ?4
                   AND rtrim(f.observed_at, 'Z') <= rtrim(?5, 'Z')
                   AND rtrim(r.finished_at, 'Z') <= rtrim(?5, 'Z')
                   AND r.status = 'succeeded'
                   AND (r.source_id <> 'cbr' OR f.to_code = 'RUB')
                   AND r.series_key = 'daily'
             )
             WHERE last_day >= ?6
             ORDER BY first_day, last_day",
        )?;
        let mut intervals = statement.query(params![
            source_id,
            dataset,
            from_code,
            to_code,
            knowledge_as_of,
            format_date(from),
        ])?;
        let mut next_uncovered = from;
        let mut complete_through = None;
        while let Some(interval) = intervals.next()? {
            let first: String = interval.get(0)?;
            if parse_date(&first)? > next_uncovered {
                break;
            }
            let last: String = interval.get(1)?;
            let last = parse_date(&last)?;
            if last >= next_uncovered {
                complete_through = Some(last);
                let Some(next_day) = last.next_day() else {
                    break;
                };
                next_uncovered = next_day;
            }
        }
        Ok(complete_through)
    }

    /// Return published key-rate observations within the range.
    pub fn key_rates_through(
        &self,
        series: &SeriesKey,
        to: &str,
        knowledge_as_of: &str,
    ) -> Result<Vec<KeyRateRow>, StoreError> {
        let mut statement = self.conn.prepare(
            "SELECT k.trade_date, k.observed_at, k.rate
             FROM key_rate_observations AS k
             JOIN sync_runs AS r ON r.id = k.sync_run_id
             WHERE k.source_id = ?1
               AND r.source_id = ?1
               AND r.dataset = ?2
               AND r.series_key = ?3
               AND k.trade_date <= ?4
               AND k.observed_at <= ?5
               AND r.status = 'succeeded'
             ORDER BY k.trade_date, k.observed_at",
        )?;
        let rows = statement.query_map(
            params![
                &series.source_id,
                &series.dataset,
                &series.series_key,
                to,
                knowledge_as_of,
            ],
            |row| {
                Ok(KeyRateRow {
                    trade_date: row.get(0)?,
                    observed_at: row.get(1)?,
                    rate: row.get(2)?,
                })
            },
        )?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }
}

fn ensure_run(connection: &Connection, run: &RunHandle) -> Result<(Date, Date), StoreError> {
    let row: Option<RunRow> = connection
        .query_row(
            "SELECT source_id, dataset, series_key, status,
                    requested_from, requested_to, lease_expires_at
             FROM sync_runs WHERE id = ?1 AND lease_token = ?2",
            params![&run.id, &run.lease_token],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()?;
    let Some((source_id, dataset, series_key, status, requested_from, requested_to, expires)) = row
    else {
        return Err(StoreError::RunNotFound);
    };
    if source_id != run.series.source_id
        || dataset != run.series.dataset
        || series_key != run.series.series_key
    {
        return Err(StoreError::RunNotFound);
    }
    if status != "running" {
        return Err(StoreError::RunNotFound);
    }
    let expires = expires.ok_or(StoreError::LeaseExpired)?;
    let expires =
        OffsetDateTime::parse(&expires, &Rfc3339).map_err(|_| StoreError::InvalidValue {
            field: "lease_expires_at",
            value: expires,
        })?;
    if expires <= OffsetDateTime::now_utc() {
        return Err(StoreError::LeaseExpired);
    }
    Ok((parse_date(&requested_from)?, parse_date(&requested_to)?))
}

/// Counts one page against the run it belongs to: the rows it carried, and the
/// page itself.
///
/// Shared by the four page kinds, so «a page is one page» cannot come to mean
/// two things as the kinds drift apart.
fn record_page(connection: &Connection, run: &RunHandle, rows: usize) -> Result<usize, StoreError> {
    let count = i64::try_from(rows).map_err(|_| StoreError::InvalidValue {
        field: "rows",
        value: rows.to_string(),
    })?;
    connection.execute(
        "UPDATE sync_runs SET pages = pages + 1, rows = rows + ?1 WHERE id = ?2",
        params![count, &run.id],
    )?;
    Ok(rows)
}

fn format_date(date: Date) -> String {
    date.format(&Iso8601::DATE)
        .expect("ISO-8601 date formatting is infallible")
}

fn format_datetime(value: OffsetDateTime) -> Result<String, StoreError> {
    value
        .to_offset(UtcOffset::UTC)
        .format(&Rfc3339)
        .map_err(|_| StoreError::InvalidValue {
            field: "lease_expires_at",
            value: value.to_string(),
        })
}

fn parse_date(value: &str) -> Result<Date, StoreError> {
    Date::parse(value, &Iso8601::DATE).map_err(|_| StoreError::InvalidValue {
        field: "date",
        value: value.to_owned(),
    })
}

/// One publication step alone, in a transaction of its own.
///
/// ADR 0042 point 1 made a series' publication one transaction, so the store
/// no longer offers a page write that commits by itself — deliberately, since
/// this process keeps a second connection to the same file for market reads.
/// A fixture still needs to write one page and read it back, and this trait is
/// that and nothing else: each method wraps the within-transaction form in the
/// same `BEGIN IMMEDIATE` the adapter's `Store::transact` uses.
///
/// Test-only, like [`crate::fault`]: the feature that exposes it is refused in
/// a release build by the `compile_error!` in the crate root.
#[cfg(any(test, feature = "test-support"))]
pub trait FixturePublication {
    fn record_prices(
        &mut self,
        run: &RunHandle,
        raw_hash: &str,
        observations: &[PriceRow],
    ) -> Result<usize, StoreError>;
    fn record_accrued_interest(
        &mut self,
        run: &RunHandle,
        raw_hash: &str,
        observations: &[AccruedInterestRow],
    ) -> Result<usize, StoreError>;
    fn record_fx(
        &mut self,
        run: &RunHandle,
        raw_hash: &str,
        observations: &[FxRow],
    ) -> Result<usize, StoreError>;
    fn record_key_rate(
        &mut self,
        run: &RunHandle,
        raw_hash: &str,
        observations: &[KeyRateRow],
    ) -> Result<usize, StoreError>;
    fn finish_run(
        &mut self,
        run: &RunHandle,
        outcome: RunOutcome,
        coverage: Option<Coverage>,
    ) -> Result<(), StoreError>;
}

#[cfg(any(test, feature = "test-support"))]
impl FixturePublication for SqliteStore {
    fn record_prices(
        &mut self,
        run: &RunHandle,
        raw_hash: &str,
        observations: &[PriceRow],
    ) -> Result<usize, StoreError> {
        self.with_immediate_transaction(std::convert::identity, |store| {
            store.record_prices_within(run, raw_hash, observations)
        })
    }

    fn record_accrued_interest(
        &mut self,
        run: &RunHandle,
        raw_hash: &str,
        observations: &[AccruedInterestRow],
    ) -> Result<usize, StoreError> {
        self.with_immediate_transaction(std::convert::identity, |store| {
            store.record_accrued_interest_within(run, raw_hash, observations)
        })
    }

    fn record_fx(
        &mut self,
        run: &RunHandle,
        raw_hash: &str,
        observations: &[FxRow],
    ) -> Result<usize, StoreError> {
        self.with_immediate_transaction(std::convert::identity, |store| {
            store.record_fx_within(run, raw_hash, observations)
        })
    }

    fn record_key_rate(
        &mut self,
        run: &RunHandle,
        raw_hash: &str,
        observations: &[KeyRateRow],
    ) -> Result<usize, StoreError> {
        self.with_immediate_transaction(std::convert::identity, |store| {
            store.record_key_rate_within(run, raw_hash, observations)
        })
    }

    fn finish_run(
        &mut self,
        run: &RunHandle,
        outcome: RunOutcome,
        coverage: Option<Coverage>,
    ) -> Result<(), StoreError> {
        self.with_immediate_transaction(std::convert::identity, |store| {
            store.finish_run_within(run, outcome, coverage)
        })
    }
}
