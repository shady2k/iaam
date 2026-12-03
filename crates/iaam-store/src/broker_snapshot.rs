//! The broker's own portfolio answer, kept beside the journal
//! (`iaam-xzz5.8`, `iaam-xzz5.11`).
//!
//! A sync fetches the portfolio for its assertions and, before this module,
//! reduced the answer to one control claim per instrument. The current price,
//! the accrued coupon, the blocked flag, the blocked lots and the moment of
//! the answer itself were all dropped at that point — the broker's own view
//! of what the owner holds was not readable anywhere afterwards without a
//! second broker call, which a read-only route must never make.
//!
//! Two rules shape the tables behind this module:
//!
//! - **It is not a journal fact.** The journal says what the owner's money
//!   did; this says what the broker reported at one moment. Nothing here is
//!   appended to the journal, nothing here is a valuation, and the journal's
//!   own positions stay the source of every price the system values.
//! - **Only the latest answer is the answer.** One row per owner, account and
//!   broker. A sync that brings an older answer — the transport may serve a
//!   yesterday response from its cache (`iaam-vg8te.1.1`) — must not displace
//!   the newer one it already holds.
//!
//! The store keeps the broker's numbers as the text the adapter stated and
//! interprets none of them: the quantities are decimals, the prices may be
//! percentages of a nominal, and turning either into money is the core's
//! decision ([`iaam_core::report::broker_snapshot`]), never this crate's.

use iaam_core::ids::{AccountId, InstrumentId, OwnerId};
use iaam_core::money::CurrencyCode;
use rusqlite::{OptionalExtension, params};
use time::Date;
use time::format_description::well_known::Iso8601;
use uuid::Uuid;

use crate::{SqliteStore, StoreError, now};

/// The channel's answer dated by the question or by the answer itself, exactly
/// as [`iaam_app::ports::PortfolioAsOf`] spells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotAsOf {
    Requested,
    Current,
}

impl SnapshotAsOf {
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::Current => "current",
        }
    }

    fn parse(code: &str) -> Result<Self, StoreError> {
        match code {
            "requested" => Ok(Self::Requested),
            "current" => Ok(Self::Current),
            other => Err(StoreError::SnapshotDecode(format!(
                "unknown portfolio as_of {other:?}"
            ))),
        }
    }
}

/// One position as the broker stated it. Every number is the adapter's own
/// decimal text; `blocked` is the broker's flag and `blocked_lots` its own
/// quantity in lots, deliberately in separate columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerPortfolioPositionRecord {
    pub instrument: InstrumentId,
    /// `instrumentType` from the answer, uninterpreted.
    pub instrument_type: Option<String>,
    pub quantity: String,
    pub quantity_lots: Option<String>,
    pub blocked: Option<bool>,
    pub blocked_lots: Option<String>,
    pub current_price: Option<String>,
    pub current_price_currency: Option<CurrencyCode>,
    pub accrued_coupon: Option<String>,
    pub accrued_coupon_currency: Option<CurrencyCode>,
}

/// The header of the broker's latest answer for one account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerPortfolioSnapshotRecord {
    pub id: Uuid,
    pub owner: OwnerId,
    pub account: AccountId,
    pub broker: String,
    pub source: String,
    pub as_of: SnapshotAsOf,
    /// The answer's own UTC day, when the transport gave one.
    pub observed_on: Option<Date>,
    /// The instant the transport first saw the answer, Unix nanoseconds.
    pub observed_at_ns: i64,
    /// The interval the sync covered, inclusive ends.
    pub range_from: Date,
    pub range_to: Date,
}

/// The snapshot with its positions, as one read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerPortfolioSnapshot {
    pub snapshot: BrokerPortfolioSnapshotRecord,
    pub positions: Vec<BrokerPortfolioPositionRecord>,
}

/// What became of one blocked-asset arrival the sync derived or withheld.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockedArrivalOutcome {
    /// The derived arrival event was appended in this sync.
    Recorded,
    /// It was already in the journal and the sync left it alone.
    AlreadyRecorded,
    /// Nothing was derived; the code says why.
    SetAside,
}

impl BlockedArrivalOutcome {
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Recorded => "recorded",
            Self::AlreadyRecorded => "already_recorded",
            Self::SetAside => "set_aside",
        }
    }

    fn parse(code: &str) -> Result<Self, StoreError> {
        match code {
            "recorded" => Ok(Self::Recorded),
            "already_recorded" => Ok(Self::AlreadyRecorded),
            "set_aside" => Ok(Self::SetAside),
            other => Err(StoreError::SnapshotDecode(format!(
                "unknown blocked-arrival outcome {other:?}"
            ))),
        }
    }
}

/// One paired withdrawal of a blocked instrument, with its outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerBlockedArrivalRecord {
    pub instrument: InstrumentId,
    pub withdrawal_operation_id: String,
    pub redemption_operation_id: Option<String>,
    pub outcome: BlockedArrivalOutcome,
    /// The reason code for a set-aside arrival; absent for a recorded one.
    pub code: Option<String>,
    pub detail: Option<String>,
}

impl SqliteStore {
    /// Record the latest portfolio answer of one account, with its positions
    /// and the blocked arrivals of the sync that produced it.
    ///
    /// The write is one transaction: a header without its positions is a
    /// snapshot that claims the broker held nothing. An answer older than the
    /// one already stored is ignored in full — neither its positions nor its
    /// arrivals replace what the newer answer said.
    pub fn record_broker_portfolio_snapshot(
        &self,
        snapshot: &BrokerPortfolioSnapshotRecord,
        positions: &[BrokerPortfolioPositionRecord],
        arrivals: &[BrokerBlockedArrivalRecord],
    ) -> Result<(), StoreError> {
        let latest: Option<i64> = self
            .conn
            .query_row(
                "SELECT observed_at FROM broker_portfolio_snapshots
                 WHERE owner = ?1 AND account = ?2 AND broker = ?3",
                params![
                    snapshot.owner.inner().to_string(),
                    snapshot.account.inner().to_string(),
                    snapshot.broker,
                ],
                |row| row.get(0),
            )
            .optional()?;
        if latest.is_some_and(|latest| latest > snapshot.observed_at_ns) {
            return Ok(());
        }
        let transaction = self.conn.unchecked_transaction()?;
        transaction.execute(
            "DELETE FROM broker_portfolio_snapshots
             WHERE owner = ?1 AND account = ?2 AND broker = ?3",
            params![
                snapshot.owner.inner().to_string(),
                snapshot.account.inner().to_string(),
                snapshot.broker,
            ],
        )?;
        transaction.execute(
            "INSERT INTO broker_portfolio_snapshots
                 (id, owner, account, broker, source, as_of, observed_on,
                  observed_at, recorded_at, range_from, range_to)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                snapshot.id.to_string(),
                snapshot.owner.inner().to_string(),
                snapshot.account.inner().to_string(),
                snapshot.broker,
                snapshot.source,
                snapshot.as_of.code(),
                snapshot.observed_on.map(date_text).transpose()?,
                snapshot.observed_at_ns,
                now(),
                date_text(snapshot.range_from)?,
                date_text(snapshot.range_to)?,
            ],
        )?;
        {
            let mut statement = transaction.prepare(
                "INSERT INTO broker_portfolio_positions
                     (snapshot, instrument, instrument_type, quantity, quantity_lots,
                      blocked, blocked_lots, current_price, current_price_currency,
                      accrued_coupon, accrued_coupon_currency)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )?;
            for position in positions {
                statement.execute(params![
                    snapshot.id.to_string(),
                    position.instrument.inner().to_string(),
                    position.instrument_type,
                    position.quantity,
                    position.quantity_lots,
                    position.blocked.map(i64::from),
                    position.blocked_lots,
                    position.current_price,
                    position.current_price_currency.map(CurrencyCode::code),
                    position.accrued_coupon,
                    position.accrued_coupon_currency.map(CurrencyCode::code),
                ])?;
            }
        }
        {
            let mut statement = transaction.prepare(
                "INSERT INTO broker_blocked_arrivals
                     (snapshot, instrument, withdrawal_operation_id,
                      redemption_operation_id, outcome, code, detail, recorded_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for arrival in arrivals {
                statement.execute(params![
                    snapshot.id.to_string(),
                    arrival.instrument.inner().to_string(),
                    arrival.withdrawal_operation_id,
                    arrival.redemption_operation_id,
                    arrival.outcome.code(),
                    arrival.code,
                    arrival.detail,
                    now(),
                ])?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    /// The latest answer of one owner's account at one broker, with its
    /// positions. One row per account and broker, so this is one header read
    /// and one positions read — never the journal.
    pub fn latest_broker_portfolio_snapshot(
        &self,
        owner: OwnerId,
        account: AccountId,
        broker: &str,
    ) -> Result<Option<BrokerPortfolioSnapshot>, StoreError> {
        let header = self
            .conn
            .query_row(
                "SELECT id, owner, account, broker, source, as_of, observed_on,
                        observed_at, recorded_at, range_from, range_to
                 FROM broker_portfolio_snapshots
                 WHERE owner = ?1 AND account = ?2 AND broker = ?3",
                params![
                    owner.inner().to_string(),
                    account.inner().to_string(),
                    broker,
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, i64>(7)?,
                        row.get::<_, String>(8)?,
                        row.get::<_, String>(9)?,
                        row.get::<_, String>(10)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            id,
            owner_text,
            account_text,
            broker,
            source,
            as_of,
            observed_on,
            observed_at_ns,
            _recorded_at,
            range_from,
            range_to,
        )) = header
        else {
            return Ok(None);
        };
        let snapshot = BrokerPortfolioSnapshotRecord {
            id: parse_uuid(&id)?,
            owner: OwnerId(parse_uuid(&owner_text)?),
            account: AccountId(parse_uuid(&account_text)?),
            broker,
            source,
            as_of: SnapshotAsOf::parse(&as_of)?,
            observed_on: observed_on.map(|text| parse_date(&text)).transpose()?,
            observed_at_ns,
            range_from: parse_date(&range_from)?,
            range_to: parse_date(&range_to)?,
        };
        let mut statement = self.conn.prepare(
            "SELECT instrument, instrument_type, quantity, quantity_lots, blocked,
                    blocked_lots, current_price, current_price_currency,
                    accrued_coupon, accrued_coupon_currency
             FROM broker_portfolio_positions
             WHERE snapshot = ?1
             ORDER BY instrument",
        )?;
        let positions = statement
            .query_map(params![snapshot.id.to_string()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, Option<String>>(9)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let positions = positions
            .into_iter()
            .map(|row| {
                Ok(BrokerPortfolioPositionRecord {
                    instrument: InstrumentId(parse_uuid(&row.0)?),
                    instrument_type: row.1,
                    quantity: row.2,
                    quantity_lots: row.3,
                    blocked: row.4.map(|value| value != 0),
                    blocked_lots: row.5,
                    current_price: row.6,
                    current_price_currency: row.7.as_deref().map(parse_currency).transpose()?,
                    accrued_coupon: row.8,
                    accrued_coupon_currency: row.9.as_deref().map(parse_currency).transpose()?,
                })
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        Ok(Some(BrokerPortfolioSnapshot {
            snapshot,
            positions,
        }))
    }

    /// What became of each blocked-asset arrival of one instrument in one
    /// snapshot, newest withdrawal first. The caller passes the snapshot it
    /// read, so a diagnostic read names the sync it speaks about.
    pub fn broker_blocked_arrivals(
        &self,
        snapshot: Uuid,
        instrument: InstrumentId,
    ) -> Result<Vec<BrokerBlockedArrivalRecord>, StoreError> {
        let mut statement = self.conn.prepare(
            "SELECT instrument, withdrawal_operation_id, redemption_operation_id,
                    outcome, code, detail
             FROM broker_blocked_arrivals
             WHERE snapshot = ?1 AND instrument = ?2
             ORDER BY withdrawal_operation_id",
        )?;
        let rows = statement
            .query_map(
                params![snapshot.to_string(), instrument.inner().to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                    ))
                },
            )?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|row| {
                Ok(BrokerBlockedArrivalRecord {
                    instrument: InstrumentId(parse_uuid(&row.0)?),
                    withdrawal_operation_id: row.1,
                    redemption_operation_id: row.2,
                    outcome: BlockedArrivalOutcome::parse(&row.3)?,
                    code: row.4,
                    detail: row.5,
                })
            })
            .collect()
    }
}

fn date_text(date: Date) -> Result<String, StoreError> {
    date.format(&Iso8601::DATE)
        .map_err(|error| StoreError::SnapshotDecode(format!("unformattable date: {error}")))
}

fn parse_date(text: &str) -> Result<Date, StoreError> {
    Date::parse(text, &Iso8601::DATE)
        .map_err(|error| StoreError::SnapshotDecode(format!("unreadable date {text:?}: {error}")))
}

fn parse_uuid(text: &str) -> Result<Uuid, StoreError> {
    Uuid::parse_str(text).map_err(|error| {
        StoreError::SnapshotDecode(format!("unreadable identifier {text:?}: {error}"))
    })
}

fn parse_currency(code: &str) -> Result<CurrencyCode, StoreError> {
    CurrencyCode::from_code(code)
        .ok_or_else(|| StoreError::SnapshotDecode(format!("unknown currency {code:?}")))
}
