//! Month-end period close per contour (`YYYY-MM`) with hard blocking gates.
//!
//! Closing a month records that a contour's figures for that calendar month
//! have been verified against three hard gates:
//!
//! 1. **Undecomposed outflows**: `not_decomposed` count in the contour's
//!    [`MoneyFlow`] fold must be zero across every currency.
//! 2. **Stale accounts**: every active account in the contour must have its
//!    last effective operation date on or after the last day of the period,
//!    unless an explicit "no operations for the remainder of the period"
//!    confirmation has been recorded for that account and month.
//! 3. **Unpaired internal transfers**: no unpaired `OwnAccountMovement` or
//!    `UnresolvedOwnAccountMovement` event and no unconfirmed internal
//!    candidate pair between contour accounts may remain in the period.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;
use time::{Date, Month, OffsetDateTime};

use crate::contour::{ContourDefinition, ContourId, ContourVersion};
use crate::ids::{AccountId, EventId};
use crate::money::{CurrencyCode, Money};
use crate::projection::money_flow::{DateWindow, MoneyFlow, MoneyFlowError, UndecomposedCause};

/// A calendar month (`YYYY-MM`) that may be checked and closed for a contour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Period {
    year: i32,
    month: u8,
}

/// Reason a calendar month string or components were rejected.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PeriodError {
    #[error("invalid period format {raw:?}: expected YYYY-MM")]
    Format { raw: String },
    #[error("invalid month {month}: expected 1..=12")]
    InvalidMonth { month: u8 },
    #[error("year {year} is outside the supported calendar range")]
    InvalidYear { year: i32 },
}

impl Period {
    /// Constructs a period from a calendar year and month (`1..=12`).
    pub fn new(year: i32, month: u8) -> Result<Self, PeriodError> {
        let m = Month::try_from(month).map_err(|_| PeriodError::InvalidMonth { month })?;
        Date::from_calendar_date(year, m, 1).map_err(|_| PeriodError::InvalidYear { year })?;
        Ok(Self { year, month })
    }

    /// Parses a strict `YYYY-MM` string.
    pub fn parse(raw: &str) -> Result<Self, PeriodError> {
        let bytes = raw.as_bytes();
        if bytes.len() != 7 || bytes[4] != b'-' {
            return Err(PeriodError::Format {
                raw: raw.to_owned(),
            });
        }
        let year_str = &raw[..4];
        let month_str = &raw[5..7];
        if !year_str.bytes().all(|b| b.is_ascii_digit())
            || !month_str.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(PeriodError::Format {
                raw: raw.to_owned(),
            });
        }
        let year: i32 = year_str.parse().map_err(|_| PeriodError::Format {
            raw: raw.to_owned(),
        })?;
        let month: u8 = month_str.parse().map_err(|_| PeriodError::Format {
            raw: raw.to_owned(),
        })?;
        Self::new(year, month)
    }

    #[must_use]
    pub const fn year(self) -> i32 {
        self.year
    }

    #[must_use]
    pub const fn month(self) -> u8 {
        self.month
    }

    /// First calendar day of the month (inclusive).
    #[must_use]
    pub fn start_date(self) -> Date {
        let month = Month::try_from(self.month).expect("Period validates month on construction");
        Date::from_calendar_date(self.year, month, 1)
            .expect("Period validates year on construction")
    }

    /// Last calendar day of the month (inclusive), accounting for leap years.
    #[must_use]
    pub fn end_date(self) -> Date {
        let month = Month::try_from(self.month).expect("Period validates month on construction");
        let last_day = month.length(self.year);
        Date::from_calendar_date(self.year, month, last_day)
            .expect("Period validates calendar date on construction")
    }

    /// Inclusive [`DateWindow`] covering the full month.
    #[must_use]
    pub fn window(self) -> DateWindow {
        DateWindow {
            from: self.start_date(),
            to: self.end_date(),
        }
    }
}

impl fmt::Display for Period {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}", self.year, self.month)
    }
}

impl FromStr for Period {
    type Err = PeriodError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for Period {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Period {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// An explicit confirmation that an account had no operations during the
/// remainder of a calendar month (after its last recorded operation date).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoActivityConfirmation {
    pub contour: ContourId,
    pub account: AccountId,
    pub period: Period,
    pub recorded_at: OffsetDateTime,
    pub note: Option<String>,
}

/// Recorded closure of a contour's calendar month.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedPeriod {
    pub contour: ContourId,
    pub contour_version: ContourVersion,
    pub period: Period,
    pub closed_at: OffsetDateTime,
    pub note: Option<String>,
}

/// Gate 1 blocker: undecomposed outflow rows in the contour for the period.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndecomposedOutflowBlocker {
    pub account: AccountId,
    pub currency: CurrencyCode,
    pub cause: UndecomposedCause,
    pub count: u64,
    pub amount: Money,
}

/// Gate 2 blocker: an active contour account whose last operation date is
/// earlier than the end of the period (with no confirmation recorded).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaleAccountBlocker {
    pub account: AccountId,
    pub last_effective_date: Option<Date>,
    pub expected_through: Date,
}

/// What kind of unpaired single-leg internal transfer event was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum UnpairedLegKind {
    OwnAccountMovement,
    UnresolvedOwnAccountMovement,
}

/// Gate 3 blocker: an unpaired internal transfer inside the contour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnpairedTransferBlocker {
    /// An `OwnAccountMovement` or `UnresolvedOwnAccountMovement` event on a
    /// contour account during the period that has not been paired into a
    /// `CashTransfer`.
    UnpairedLeg {
        event: EventId,
        account: AccountId,
        date: Date,
        kind: UnpairedLegKind,
        amount: Money,
    },
    /// Two matching cash legs between accounts of the same contour within the
    /// transfer-pairing proposal window that have not been confirmed as one
    /// transfer.
    CandidatePair {
        outgoing_event: EventId,
        incoming_event: EventId,
        from_account: AccountId,
        to_account: AccountId,
        outgoing_date: Date,
        incoming_date: Date,
        amount: Money,
    },
}

/// Structured blockers across all three period-close gates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeriodCloseBlockers {
    pub undecomposed_outflows: Vec<UndecomposedOutflowBlocker>,
    pub stale_accounts: Vec<StaleAccountBlocker>,
    pub unpaired_transfers: Vec<UnpairedTransferBlocker>,
}

impl PeriodCloseBlockers {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.undecomposed_outflows.is_empty()
            && self.stale_accounts.is_empty()
            && self.unpaired_transfers.is_empty()
    }
}

/// Full readiness evaluation for closing a contour's calendar month.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeriodCloseStatus {
    pub contour: ContourId,
    pub contour_version: ContourVersion,
    pub period: Period,
    pub closed: Option<ClosedPeriod>,
    pub can_close: bool,
    pub blockers: PeriodCloseBlockers,
    pub no_activity_confirmations: Vec<NoActivityConfirmation>,
}

/// Inputs for evaluating the three hard period-close gates.
pub struct PeriodCloseInputs<'a> {
    pub contour: &'a ContourDefinition,
    pub period: Period,
    pub flow: &'a MoneyFlow,
    pub last_effective_dates: &'a BTreeMap<AccountId, Option<Date>>,
    pub inactive_accounts: &'a BTreeSet<AccountId>,
    pub confirmed_no_activity: &'a BTreeSet<AccountId>,
    pub unpaired_transfers: Vec<UnpairedTransferBlocker>,
}

/// Evaluates the three hard gates for closing `period` on `contour`.
///
/// - **Gate 1**: every undecomposed entry from `flow` with `count > 0`, across
///   every currency in the flow.
/// - **Gate 2**: every active contour account whose last effective date is
///   missing or strictly earlier than `period.end_date()`, unless it appears in
///   `confirmed_no_activity`.
/// - **Gate 3**: any unpaired internal transfer blockers already extracted for
///   the contour and period.
pub fn evaluate_period_close(
    inputs: PeriodCloseInputs<'_>,
) -> Result<PeriodCloseBlockers, MoneyFlowError> {
    let PeriodCloseInputs {
        contour,
        period,
        flow,
        last_effective_dates,
        inactive_accounts,
        confirmed_no_activity,
        unpaired_transfers,
    } = inputs;
    let mut undecomposed_outflows = Vec::new();
    for currency in flow.currencies() {
        for (account, cause, count, amount) in flow.not_decomposed_by_account_and_cause(currency)? {
            if count > 0 {
                undecomposed_outflows.push(UndecomposedOutflowBlocker {
                    account,
                    currency,
                    cause,
                    count,
                    amount,
                });
            }
        }
    }

    let expected_through = period.end_date();
    let mut stale_accounts = Vec::new();
    for account in contour.accounts() {
        if inactive_accounts.contains(&account) || confirmed_no_activity.contains(&account) {
            continue;
        }
        let last_effective_date = last_effective_dates.get(&account).copied().flatten();
        let is_stale = match last_effective_date {
            None => true,
            Some(date) => date < expected_through,
        };
        if is_stale {
            stale_accounts.push(StaleAccountBlocker {
                account,
                last_effective_date,
                expected_through,
            });
        }
    }

    Ok(PeriodCloseBlockers {
        undecomposed_outflows,
        stale_accounts,
        unpaired_transfers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contour::ContourVersion;
    use crate::money::PostedMinor;
    use uuid::Uuid;

    fn acc(n: u128) -> AccountId {
        AccountId(Uuid::from_u128(n))
    }

    #[test]
    fn period_parses_and_computes_bounds_including_leap_year() {
        let feb_leap = Period::parse("2024-02").unwrap();
        assert_eq!(feb_leap.year(), 2024);
        assert_eq!(feb_leap.month(), 2);
        assert_eq!(feb_leap.to_string(), "2024-02");
        assert_eq!(
            feb_leap.start_date(),
            Date::from_calendar_date(2024, Month::February, 1).unwrap()
        );
        assert_eq!(
            feb_leap.end_date(),
            Date::from_calendar_date(2024, Month::February, 29).unwrap()
        );

        let feb_common = Period::parse("2026-02").unwrap();
        assert_eq!(
            feb_common.end_date(),
            Date::from_calendar_date(2026, Month::February, 28).unwrap()
        );

        let dec = Period::parse("2026-12").unwrap();
        assert_eq!(
            dec.end_date(),
            Date::from_calendar_date(2026, Month::December, 31).unwrap()
        );

        assert!(Period::parse("2026-13").is_err());
        assert!(Period::parse("2026-00").is_err());
        assert!(Period::parse("2026-2").is_err());
        assert!(Period::parse("2026/02").is_err());
        assert!(Period::parse("abcd-02").is_err());

        let parsed: Period = "2026-12".parse().unwrap();
        assert_eq!(parsed, dec);
        assert!("2026-99".parse::<Period>().is_err());

        let serialized = serde_json::to_string(&dec).unwrap();
        assert_eq!(serialized, "\"2026-12\"");
        let deserialized: Period = serde_json::from_str(&serialized).unwrap();
        assert_eq!(deserialized, dec);
        assert!(serde_json::from_str::<Period>("\"bad\"").is_err());
    }

    #[test]
    fn gate_two_flags_stale_and_empty_accounts_unless_confirmed_or_inactive() {
        let fresh = acc(1);
        let stale = acc(2);
        let empty = acc(3);
        let confirmed = acc(4);
        let retired = acc(5);
        let contour = ContourDefinition::new(
            ContourId(Uuid::from_u128(100)),
            ContourVersion(1),
            [fresh, stale, empty, confirmed, retired],
        );
        let period = Period::parse("2026-12").unwrap();
        let mut last_dates = BTreeMap::new();
        last_dates.insert(
            fresh,
            Some(Date::from_calendar_date(2026, Month::December, 31).unwrap()),
        );
        last_dates.insert(
            stale,
            Some(Date::from_calendar_date(2026, Month::December, 20).unwrap()),
        );
        last_dates.insert(
            confirmed,
            Some(Date::from_calendar_date(2026, Month::December, 10).unwrap()),
        );
        let inactive = BTreeSet::from([retired]);
        let confirmed_set = BTreeSet::from([confirmed]);

        let blockers = evaluate_period_close(PeriodCloseInputs {
            contour: &contour,
            period,
            flow: &MoneyFlow::new(),
            last_effective_dates: &last_dates,
            inactive_accounts: &inactive,
            confirmed_no_activity: &confirmed_set,
            unpaired_transfers: vec![],
        })
        .unwrap();

        assert!(blockers.undecomposed_outflows.is_empty());
        assert!(blockers.unpaired_transfers.is_empty());
        assert_eq!(blockers.stale_accounts.len(), 2);
        let stale_ids: BTreeSet<AccountId> =
            blockers.stale_accounts.iter().map(|b| b.account).collect();
        assert_eq!(stale_ids, BTreeSet::from([stale, empty]));
        assert!(!blockers.is_empty());
        let _ = PostedMinor::new(0);
    }
}
