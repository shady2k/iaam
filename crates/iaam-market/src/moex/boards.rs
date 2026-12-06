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
//!
//! Board and market are not the whole address: MOEX ISS lists `shares` and
//! `bonds` under more than one engine (`otc/shares`, `offboard/bonds`), and only
//! the `stock` engine carries the quotation basis and the bond schedules the
//! valuation needs. The engine is therefore part of the question, never a
//! detail of the answer.
//!
//! **Known limit.** A move that leaves the old and the new board sharing days —
//! `SBER`'s `EQBR` (`2011-11-21..2013-08-30`) and `TQBR`
//! (`2013-03-25..`) overlap through the T+0→T+2 transition — keeps the early
//! days of the overlap out of reach: the old board's window meets the primary's,
//! so it is not added, and the days before the primary's `history_from` have no
//! board of this answer. `LQDT`'s move (`TQTF` till 2026-06-19, `TQBR` from
//! 2026-06-22) leaves a gap between the windows and is read whole. Splitting an
//! overlapping window is left undone rather than guessed: the day a board
//! stopped carrying a security is a fact the exchange states, and the day it
//! lost it to another board is not.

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
///
/// The description is asked for beside the boards, in the same request, because
/// the two answer one question: a code the catalogue states through a broker's
/// ticker is only this instrument's when the exchange's own ISIN for that code
/// is the instrument's. Reading them apart would ask twice what one answer
/// settles, and would leave a window in which a code was checked against one
/// answer and boards taken from another.
#[must_use]
pub fn boards_request(secid: &str) -> HttpRequest {
    let path = format!("/iss/securities/{secid}.json");
    HttpRequest::get(Destination::MoexIss, &path)
        .with_query("iss.meta", "off")
        .with_query("iss.only", "description,boards")
}

/// The ISIN the exchange states for a security code.
///
/// `None` means the answer holds no description block or names no ISIN, which
/// cannot confirm that a code is this instrument's — a refusal, not agreement.
pub fn parse_isin(body: &[u8]) -> Result<Option<String>, MarketError> {
    let root: Value =
        serde_json::from_slice(body).map_err(|error| MarketError::Malformed(error.to_string()))?;
    let Some(block) = root.get("description") else {
        return Ok(None);
    };
    let names = column_names(block)?;
    let name_at = names
        .iter()
        .position(|candidate| candidate.eq_ignore_ascii_case("name"));
    let value_at = names
        .iter()
        .position(|candidate| candidate.eq_ignore_ascii_case("value"));
    let (Some(name_at), Some(value_at)) = (name_at, value_at) else {
        return Err(MarketError::Malformed(
            "description block without name and value".to_owned(),
        ));
    };
    let rows = block
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| MarketError::Malformed("missing data in description".to_owned()))?;
    for row in rows {
        let name = row.get(name_at).and_then(Value::as_str);
        if !name.is_some_and(|name| name.eq_ignore_ascii_case("ISIN")) {
            continue;
        }
        let value = row.get(value_at).and_then(Value::as_str).map(str::trim);
        return Ok(value.filter(|value| !value.is_empty()).map(str::to_owned));
    }
    Ok(None)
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
    ///
    /// A board the exchange still trades on is not refused for ending before
    /// the interval starts: `history_till` is the last session the exchange has
    /// published, not the day the security left the board, so on a weekend, on
    /// the current day, or on a Monday before the day's history is out, an
    /// active board's window ends before the interval begins. A board that is
    /// no longer traded is the other case: its `history_till` is the day it
    /// stopped carrying the security, and a window ending before the interval
    /// is a board of other days.
    #[must_use]
    pub fn intersects(&self, from: Date, to: Date) -> bool {
        self.history_from.is_none_or(|start| start <= to)
            && (self.is_traded || self.history_till.is_none_or(|end| end >= from))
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
    ///
    /// A window is the evidence: an auxiliary board is regularly listed as
    /// traded with no history at all, and such a row says nothing about the
    /// days in question while its missing bounds would claim every day there
    /// is. The one board without a window that still says something is an
    /// active primary board: the exchange's own answer to "where does this
    /// trade now".
    fn has_evidence(&self) -> bool {
        self.history_from.is_some()
            || self.history_till.is_some()
            || (self.is_traded && self.is_primary)
    }

    /// Prefer the primary board, then a traded one, then a stable name.
    ///
    /// The primary board comes first because it is the exchange's own answer:
    /// a delisted security keeps a primary board that no longer trades, and an
    /// auxiliary board that still does must not take its place. Choosing the
    /// traded one first let an empty auxiliary row displace the board that
    /// actually carried the days asked for.
    fn preference(&self) -> (bool, bool, &str) {
        (!self.is_primary, !self.is_traded, self.board.as_str())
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
    // An empty string is not a name: a row carrying one cannot be read as a
    // board, and a path built from it would ask for nothing.
    let text = |row: &Value, at: Option<usize>| -> Option<String> {
        row.get(at?)?
            .as_str()
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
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
            Some(text) => parse_date(&text).map(Some),
            None => Ok(None),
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

/// The boards of one engine and market that carried this security over
/// `[from, to]`, in day order.
///
/// Empty means the exchange lists no board of this engine and market carrying
/// any day of the interval, which is a refusal the caller names — not a licence
/// to use a board the exchange never stated.
///
/// The engine is part of the address, not a detail: `otc/shares` and
/// `offboard/bonds` are well-formed boards whose observations the parser can
/// only record with an unknown quotation basis, and whose bonds carry no
/// schedule. A board of another engine is never an answer.
///
/// The primary board is taken first, because it is the exchange's own answer to
/// "where does this trade today". A second board is added only when its window
/// does not meet any chosen board's: that is a security that moved between
/// boards, and the joined windows cover the interval without publishing one day
/// twice. Boards whose windows overlap the primary's describe other trading
/// modes of the same days (`SMAL`, `SPEQ`) and are left out.
#[must_use]
pub fn resolve_boards(
    boards: &[MoexBoard],
    engine: &str,
    market: &str,
    from: Date,
    to: Date,
) -> Vec<MoexBoard> {
    let mut candidates: Vec<&MoexBoard> = boards
        .iter()
        .filter(|board| {
            board.engine.eq_ignore_ascii_case(engine) && board.market.eq_ignore_ascii_case(market)
        })
        .filter(|board| board.has_evidence())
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
    use time::macros::date;

    /// The description block beside the boards, as the exchange publishes it:
    /// one row per named field.
    const LQDT_DESCRIPTION: &str = r#"{"description":{
      "columns":["name","title","value","type"],
      "data":[
        ["SECID","Код","LQDT","string"],
        ["ISIN","ISIN код","RU000A0JZ0Q9","string"],
        ["NAME","Наименование","ВИМ Ликвидность","string"]
      ]}}"#;

    fn with_description(boards: &str, description: &str) -> Vec<u8> {
        let mut root: serde_json::Value = serde_json::from_str(boards).expect("boards json");
        let extra: serde_json::Value = serde_json::from_str(description).expect("description json");
        root["description"] = extra["description"].clone();
        serde_json::to_vec(&root).expect("combined json")
    }

    #[test]
    fn the_exchange_s_own_isin_is_read_beside_the_boards() {
        let body = with_description(LQDT, LQDT_DESCRIPTION);
        assert_eq!(
            parse_isin(&body).expect("description read"),
            Some("RU000A0JZ0Q9".to_owned())
        );
        // The boards are still read from the same answer.
        assert!(!parse_boards(&body).expect("boards read").is_empty());
    }

    #[test]
    fn an_answer_without_a_description_confirms_nothing() {
        assert_eq!(parse_isin(LQDT.as_bytes()).expect("boards only"), None);
        assert_eq!(
            parse_isin(
                br#"{"description":{"columns":["name","value"],"data":[["SECID","LQDT"]]}}"#
            )
            .expect("no ISIN row"),
            None
        );
    }

    use super::*;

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
            "stock",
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
            "stock",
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
            "stock",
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
            "stock",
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
            "stock",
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
            "stock",
            "shares",
            date!(2026 - 11 - 01),
            date!(2026 - 12 - 05),
        );
        assert_eq!(resolved.len(), 1, "{resolved:?}");
        assert_eq!(resolved[0].board, "TQBR");
    }

    /// The exchange's `history_till` is the last published session, not the day
    /// the security left the board: on a weekend, or on a Monday before the
    /// day's history is out, an active primary board ends before the interval
    /// starts and still answers it.
    #[test]
    fn a_weekend_interval_is_answered_by_the_board_that_still_trades() {
        let parsed = boards(LQDT);
        for (from, to) in [
            (date!(2026 - 12 - 05), date!(2026 - 12 - 06)),
            (date!(2026 - 12 - 07), date!(2026 - 12 - 07)),
        ] {
            let resolved = resolve_boards(&parsed, "stock", "shares", from, to);
            assert_eq!(resolved.len(), 1, "{from}..{to}: {resolved:?}");
            assert_eq!(resolved[0].board, "TQBR", "{from}..{to}");
        }
    }

    /// A board that no longer trades is the other case: its `history_till` is
    /// the day it stopped carrying the security, and an interval after that day
    /// is not its own.
    #[test]
    fn a_days_after_the_move_are_not_asked_of_the_board_it_left() {
        let parsed = boards(LQDT);
        let resolved = resolve_boards(
            &parsed,
            "stock",
            "shares",
            date!(2026 - 07 - 01),
            date!(2026 - 07 - 31),
        );
        let names: Vec<&str> = resolved.iter().map(|board| board.board.as_str()).collect();
        assert_eq!(names, ["TQBR"], "{resolved:?}");
    }

    /// An auxiliary board is regularly listed as traded with no history at all.
    /// Without a window it says nothing about the days asked for, and its
    /// missing bounds would otherwise claim every day there is.
    #[test]
    fn a_board_with_no_window_does_not_displace_the_one_that_carried_the_days() {
        let parsed = boards(
            r#"{"boards":{"columns":["boardid","engine","market","is_traded",
                "is_primary","history_from","history_till"],"data":[
              ["TQBR","stock","shares",1,0,null,null],
              ["TQTF","stock","shares",0,0,"2022-07-22","2026-06-19"]
            ]}}"#,
        );
        let resolved = resolve_boards(
            &parsed,
            "stock",
            "shares",
            date!(2022 - 08 - 01),
            date!(2022 - 08 - 31),
        );
        assert_eq!(resolved.len(), 1, "{resolved:?}");
        assert_eq!(resolved[0].board, "TQTF");
    }

    /// A delisted security keeps a primary board that no longer trades; an
    /// auxiliary board that still does is not where its days are.
    #[test]
    fn the_primary_board_outranks_another_traded_one() {
        let parsed = boards(
            r#"{"boards":{"columns":["boardid","engine","market","is_traded",
                "is_primary","history_from","history_till"],"data":[
              ["TQBR","stock","shares",0,1,"2015-01-01","2024-03-01"],
              ["SMAL","stock","shares",1,0,"2011-03-01","2026-12-04"]
            ]}}"#,
        );
        let resolved = resolve_boards(
            &parsed,
            "stock",
            "shares",
            date!(2023 - 05 - 01),
            date!(2023 - 05 - 31),
        );
        assert_eq!(resolved.len(), 1, "{resolved:?}");
        assert_eq!(resolved[0].board, "TQBR", "{resolved:?}");
    }

    /// `otc/shares` and `offboard/bonds` are well-formed boards of the same
    /// markets; their observations carry no quotation basis and their bonds no
    /// schedule, so they are never an answer for the stock engine.
    #[test]
    fn a_board_of_another_engine_is_never_chosen() {
        let parsed = boards(
            r#"{"boards":{"columns":["boardid","engine","market","is_traded",
                "is_primary","history_from","history_till"],"data":[
              ["OTCBR","otc","shares",1,1,"2020-01-01","2026-12-04"],
              ["EQBR","stock","shares",1,1,"2020-01-01","2026-12-04"]
            ]}}"#,
        );
        let resolved = resolve_boards(
            &parsed,
            "stock",
            "shares",
            date!(2026 - 11 - 01),
            date!(2026 - 12 - 05),
        );
        assert_eq!(resolved.len(), 1, "{resolved:?}");
        assert_eq!(resolved[0].engine, "stock");
        assert_eq!(resolved[0].board, "EQBR");
    }

    #[test]
    fn a_row_with_an_empty_name_is_not_a_board() {
        let parsed = boards(
            r#"{"boards":{"columns":["boardid","engine","market","is_traded",
                "is_primary","history_from","history_till"],"data":[
              ["","stock","shares",1,1,null,null],
              ["TQBR","","shares",1,1,null,null],
              ["TQBR","stock","",1,1,null,null]
            ]}}"#,
        );
        assert!(parsed.is_empty(), "{parsed:?}");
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
