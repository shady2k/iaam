//! MOEX ISS security boards: where one security actually trades.
//!
//! The catalogue records the board a broker printed (`SPBRU`, `TQTF`), and that
//! board is not necessarily one the exchange publishes history for — `SPBRU` is
//! a broker's own name, and a fund moves from one board to another
//! (`LQDT` left `TQTF` on 2026-06-19 and has traded on `TQBR` since 2026-06-22).
//! Asking history for the recorded board therefore answers a well-formed empty
//! block, which is published as a success with no rows (`iaam-84p7w`).
//!
//! The exchange publishes, per security, the boards it trades on with each
//! board's history window and whether it is the primary one. That is the
//! evidence this module reads: a board is chosen from what the exchange states,
//! never from a ticker table kept here.
//!
//! One security, several boards, and one rule. Boards of one market overlap in
//! time for ordinary reasons — `SMAL` and `SPEQ` beside `TQBR` for `SBER` — and
//! those carry another trading mode, not the security's price on another day.
//! Only a board whose history window does **not** meet the chosen boards' can
//! be the one that carried the earlier or later days, and only that board is
//! added; the rest are left alone, so one day is not published twice under two
//! boards whose prices differ by nothing a reader could see.

use iaam_core::instrument::InstrumentKind;
use iaam_http::{Destination, HttpRequest};
use serde_json::Value;
use time::Date;

use super::parse::{column_names, parse_date};
use crate::error::MarketError;

/// Path of one security's description, whose `boards` block lists the boards.
///
/// `/iss/securities/{secid}.json`, not the history endpoint: the question is
/// where the exchange lists the security, which the history answer does not
/// state at all.
#[must_use]
pub fn boards_request(secid: &str) -> HttpRequest {
    let path = format!("/iss/securities/{secid}.json");
    HttpRequest::get(Destination::MoexIss, &path)
        .with_query("iss.meta", "off")
        .with_query("iss.only", "boards")
}

/// One board the exchange lists for a security.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoexBoard {
    /// Trading engine, for example `stock`.
    pub engine: String,
    /// Market within the engine, for example `shares`.
    pub market: String,
    /// Board identifier, for example `TQBR`.
    pub board: String,
    /// The exchange still trades the security here.
    pub is_traded: bool,
    /// The exchange's primary board for the security.
    pub is_primary: bool,
    /// First day the board carries the security, when the exchange states one.
    pub history_from: Option<Date>,
    /// Last day the board carries the security, when the exchange states one.
    pub history_till: Option<Date>,
}

impl MoexBoard {
    /// The board's window meets the interval.
    ///
    /// A bound the exchange left out is not a reason to refuse: the other bound
    /// still says which days the board cannot carry.
    #[must_use]
    pub fn intersects(&self, from: Date, to: Date) -> bool {
        self.history_from.is_none_or(|start| start <= to)
            && self.history_till.is_none_or(|end| end >= from)
    }

    /// The board's window meets another board's.
    ///
    /// Two windows that both lack bounds are treated as meeting: with nothing
    /// said about either, claiming they cover different days would be a guess.
    #[must_use]
    fn overlaps(&self, other: &Self) -> bool {
        let this_from = self.history_from.unwrap_or(Date::MIN);
        let this_till = self.history_till.unwrap_or(Date::MAX);
        let other_from = other.history_from.unwrap_or(Date::MIN);
        let other_till = other.history_till.unwrap_or(Date::MAX);
        this_from <= other_till && other_from <= this_till
    }

    /// The board says anything about when it carried the security.
    fn has_evidence(&self) -> bool {
        self.is_traded || self.history_from.is_some() || self.history_till.is_some()
    }

    /// Prefer a traded board, then the primary one, then a stable name.
    fn preference(&self) -> (bool, bool, &str) {
        (!self.is_traded, !self.is_primary, self.board.as_str())
    }
}

/// Parse the `boards` block of a security description.
///
/// An empty block is an answer: the exchange lists no board for that code, and
/// the caller refuses the code rather than inventing one. A block that cannot
/// be read at all is a malformed answer, which is a different fact.
pub fn parse_boards(body: &[u8]) -> Result<Vec<MoexBoard>, MarketError> {
    let root: Value =
        serde_json::from_slice(body).map_err(|error| MarketError::Malformed(error.to_string()))?;
    let block = root
        .get("boards")
        .ok_or_else(|| MarketError::Malformed("missing block boards".to_owned()))?;
    let names = column_names(block)?;
    let column = |name: &str| {
        names
            .iter()
            .position(|candidate| candidate.eq_ignore_ascii_case(name))
    };
    let board = column("boardid");
    let engine = column("engine");
    let market = column("market");
    let traded = column("is_traded");
    let primary = column("is_primary");
    let from = column("history_from");
    let till = column("history_till");
    let rows = block
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| MarketError::Malformed("missing data in boards".to_owned()))?;
    // No rows is an answer of its own: the exchange lists no board for the
    // code. The column names are only needed to read rows, so their absence
    // says nothing when there is nothing to read.
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let (Some(board), Some(engine), Some(market)) = (board, engine, market) else {
        return Err(MarketError::Malformed(
            "boards block without boardid, engine or market".to_owned(),
        ));
    };
    let text = |row: &Value, at: Option<usize>| -> Option<String> {
        row.get(at?)?.as_str().map(str::to_owned)
    };
    // The exchange prints flags as numbers in the verified answer and the same
    // contract is read by other clients as strings; both spellings are the same
    // fact.
    let flag = |row: &Value, at: Option<usize>| -> bool {
        let Some(value) = at.and_then(|at| row.get(at)) else {
            return false;
        };
        match value {
            Value::Number(number) => number.as_u64() == Some(1),
            Value::String(text) => text == "1",
            _ => false,
        }
    };
    let date = |row: &Value, at: Option<usize>| -> Result<Option<Date>, MarketError> {
        match text(row, at) {
            Some(text) if !text.is_empty() => parse_date(&text).map(Some),
            _ => Ok(None),
        }
    };
    let mut boards = Vec::with_capacity(rows.len());
    for row in rows {
        let (Some(board), Some(engine), Some(market)) = (
            text(row, Some(board)),
            text(row, Some(engine)),
            text(row, Some(market)),
        ) else {
            // A row without the three names cannot be a board at all; it is not
            // a board with a missing field, and reading it as one would name a
            // path from an empty string.
            continue;
        };
        boards.push(MoexBoard {
            engine,
            market,
            board,
            is_traded: flag(row, traded),
            is_primary: flag(row, primary),
            history_from: date(row, from)?,
            history_till: date(row, till)?,
        });
    }
    Ok(boards)
}

/// The MOEX market that holds this kind of instrument.
///
/// `None` means the catalogue's kind is not a security the exchange prices —
/// a mutual fund's unit value, a currency, a loan — and no board is asked for.
#[must_use]
pub const fn market_for(kind: InstrumentKind) -> Option<&'static str> {
    match kind {
        InstrumentKind::Share | InstrumentKind::DepositaryReceipt | InstrumentKind::Etf => {
            Some("shares")
        }
        InstrumentKind::Bond => Some("bonds"),
        InstrumentKind::MutualFund
        | InstrumentKind::Currency
        | InstrumentKind::Crypto
        | InstrumentKind::RealEstate
        | InstrumentKind::PrivateShare
        | InstrumentKind::Loan => None,
    }
}

/// The boards that carried this security over `[from, to]`, in day order.
///
/// Empty means the exchange lists no board in this market carrying any day of
/// the interval, which is a refusal the caller names — not a licence to use a
/// board the exchange never stated.
///
/// The primary board is taken first, because it is the exchange's own answer to
/// "where does this trade today". A second board is added only when its window
/// does not meet any chosen board's: that is a security that moved between
/// boards, and the joined windows cover the interval without publishing one day
/// twice. Boards whose windows overlap the primary's describe other trading
/// modes of the same days (`SMAL`, `SPEQ`) and are left out.
#[must_use]
pub fn resolve_boards(boards: &[MoexBoard], market: &str, from: Date, to: Date) -> Vec<MoexBoard> {
    let mut candidates: Vec<&MoexBoard> = boards
        .iter()
        .filter(|board| board.market.eq_ignore_ascii_case(market) && board.has_evidence())
        .filter(|board| board.intersects(from, to))
        .collect();
    candidates.sort_by(|left, right| left.preference().cmp(&right.preference()));
    let mut chosen: Vec<MoexBoard> = Vec::new();
    // The first candidate is the preferred board of the interval — the primary
    // one when the exchange names one that carried these days.
    for candidate in candidates {
        if chosen.iter().any(|board| board.overlaps(candidate)) {
            continue;
        }
        chosen.push(candidate.clone());
    }
    chosen.sort_by(|left, right| {
        left.history_from
            .cmp(&right.history_from)
            .then_with(|| left.board.cmp(&right.board))
    });
    chosen
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::date;

    /// The live shape of the block, taken from `iss/securities/LQDT.json` on
    /// 2026-12-06: a fund that left `TQTF` on 2026-06-19 and trades on `TQBR`
    /// since 2026-06-22, beside boards of other markets.
    const LQDT: &str = r#"{
      "boards": {
        "columns": ["secid", "boardid", "title", "board_group_id", "market_id",
                    "market", "engine_id", "engine", "is_traded", "decimals",
                    "history_from", "history_till", "listed_from", "listed_till",
                    "is_primary", "currencyid", "unit"],
        "data": [
          ["LQDT", "TQTF", "T+: ETF", 57, 1, "shares", 1, "stock", 0, 4,
           "2022-07-22", "2026-06-19", "2022-07-22", "2026-06-22", 0, "RUB", "M"],
          ["LQDT", "TQBR", "T+: shares", 57, 1, "shares", 1, "stock", 1, 4,
           "2026-06-22", "2026-12-04", "2026-06-22", "2026-12-06", 1, "RUB", "M"],
          ["LQDT", "LIQB", "mamc", 120, 36, "mamc", 1, "stock", 1, 4,
           "2026-01-15", "2026-01-15", "2022-07-22", "2026-12-06", 0, null, "M"],
          ["LQDT", "RPEY", "repo", 2, 3, "repo", 1, "stock", 1, 6,
           null, null, "2022-09-26", "2026-12-06", 0, "CNY", "%"]
        ]
      }
    }"#;

    fn boards(body: &str) -> Vec<MoexBoard> {
        parse_boards(body.as_bytes()).expect("boards block")
    }

    #[test]
    fn a_recent_interval_is_answered_by_the_board_the_fund_trades_on() {
        let parsed = boards(LQDT);
        let resolved = resolve_boards(
            &parsed,
            "shares",
            date!(2026 - 11 - 15),
            date!(2026 - 12 - 05),
        );
        assert_eq!(resolved.len(), 1, "{resolved:?}");
        assert_eq!(resolved[0].board, "TQBR");
        assert_eq!(resolved[0].engine, "stock");
        assert_eq!(resolved[0].market, "shares");
    }

    #[test]
    fn an_interval_before_the_move_is_answered_by_the_earlier_board() {
        let parsed = boards(LQDT);
        let resolved = resolve_boards(
            &parsed,
            "shares",
            date!(2022 - 08 - 01),
            date!(2022 - 08 - 31),
        );
        assert_eq!(resolved.len(), 1, "{resolved:?}");
        assert_eq!(resolved[0].board, "TQTF");
    }

    #[test]
    fn an_interval_spanning_the_move_is_answered_by_both_boards_in_day_order() {
        let parsed = boards(LQDT);
        let resolved = resolve_boards(
            &parsed,
            "shares",
            date!(2026 - 01 - 01),
            date!(2026 - 12 - 05),
        );
        let names: Vec<&str> = resolved.iter().map(|board| board.board.as_str()).collect();
        assert_eq!(names, ["TQTF", "TQBR"], "{resolved:?}");
    }

    #[test]
    fn boards_of_other_markets_are_never_chosen() {
        let parsed = boards(LQDT);
        let resolved = resolve_boards(
            &parsed,
            "shares",
            date!(2026 - 12 - 01),
            date!(2026 - 12 - 05),
        );
        assert!(
            resolved
                .iter()
                .all(|board| board.engine == "stock" && board.market == "shares"),
            "{resolved:?}"
        );
    }

    #[test]
    fn a_market_the_security_does_not_trade_in_answers_no_board() {
        let parsed = boards(LQDT);
        let resolved = resolve_boards(
            &parsed,
            "bonds",
            date!(2026 - 12 - 01),
            date!(2026 - 12 - 05),
        );
        assert!(resolved.is_empty(), "{resolved:?}");
    }

    /// `SBER` trades on `SMAL` and `SPEQ` beside `TQBR`, all three covering the
    /// same days: they are other trading modes of those days, not other days.
    #[test]
    fn a_board_that_overlaps_the_primary_one_is_left_out() {
        let parsed = boards(
            r#"{"boards":{"columns":["boardid","engine","market","is_traded",
                "history_from","history_till","is_primary"],"data":[
              ["TQBR","stock","shares",1,"2013-03-25","2026-12-04",1],
              ["SMAL","stock","shares",1,"2011-03-01","2026-12-04",0],
              ["SPEQ","stock","shares",1,"2018-06-29","2026-09-18",0],
              ["EQBR","stock","shares",0,"2011-11-21","2013-08-30",0]
            ]}}"#,
        );
        let resolved = resolve_boards(
            &parsed,
            "shares",
            date!(2026 - 11 - 01),
            date!(2026 - 12 - 05),
        );
        assert_eq!(resolved.len(), 1, "{resolved:?}");
        assert_eq!(resolved[0].board, "TQBR");
    }

    #[test]
    fn a_flag_written_as_a_string_is_read_as_the_same_fact() {
        let parsed = boards(
            r#"{"boards":{"columns":["boardid","engine","market","is_traded",
                "is_primary","history_from","history_till"],"data":[
              ["TQBR","stock","shares","1","1","2020-01-01","2026-12-04"]
            ]}}"#,
        );
        assert!(parsed[0].is_traded && parsed[0].is_primary, "{parsed:?}");
    }

    #[test]
    fn an_empty_block_is_an_answer_and_a_missing_one_is_not() {
        let empty = boards(r#"{"boards":{"columns":["boardid"],"data":[]}}"#);
        assert!(empty.is_empty(), "{empty:?}");
        let error = parse_boards(br#"{"description":{}}"#).expect_err("no boards block");
        assert!(matches!(error, MarketError::Malformed(_)), "{error:?}");
    }

    #[test]
    fn the_kind_names_the_market_or_nothing() {
        assert_eq!(market_for(InstrumentKind::Etf), Some("shares"));
        assert_eq!(market_for(InstrumentKind::Share), Some("shares"));
        assert_eq!(
            market_for(InstrumentKind::DepositaryReceipt),
            Some("shares")
        );
        assert_eq!(market_for(InstrumentKind::Bond), Some("bonds"));
        assert_eq!(market_for(InstrumentKind::MutualFund), None);
        assert_eq!(market_for(InstrumentKind::Currency), None);
    }
}
