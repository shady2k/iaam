//! One market sync for the whole portfolio, and the boards it trades on.
//!
//! `POST /v1/market/sync` names one source completely: engine, market, board,
//! secid and instrument. A caller filling an empty price board therefore works
//! out all of that per instrument and calls once per instrument — and the board
//! it reads from the catalogue is not necessarily one the exchange publishes
//! history for (`SPBRU`), nor the one the security trades on now (`LQDT` moved
//! from `TQTF` to `TQBR` on 2026-06-22). The request is well formed, the answer
//! is a success with no rows, and the holding stays unvalued (`iaam-84p7w`).
//!
//! This scenario derives the series from the journal and the catalogue and asks
//! the exchange where each security is listed ([`iaam_market::moex::boards`]),
//! so the caller names an interval and nothing else. Currencies and metals are
//! part of the same answer because the valuation needs them for the same
//! reason: a USD position is only worth roubles with an official rate, and a
//! metal account only with the Central Bank's accounting price.
//!
//! **One target's failure is its own answer.** A source that is down for one
//! instrument must not take the twenty that answered with it, so every target
//! is attempted and reported; the run's status is the summary of those answers.

use std::collections::{BTreeMap, BTreeSet};

use iaam_core::event::Event;
use iaam_core::ids::InstrumentId;
use iaam_core::instrument::InstrumentKind;
use iaam_core::money::CurrencyCode;
use iaam_core::projection::active_instruments;
use iaam_market::moex::boards::{
    MoexBoard, boards_request, market_for, parse_boards, resolve_boards,
};
use time::Date;

use crate::AppServices;
use crate::error::AppError;
use crate::ports::Principal;
use crate::ports::{AliasView, InstrumentView};
use crate::sync::{MarketSource, MarketSyncRequest, sync_market_with_services};

/// The interval a portfolio-wide market sync covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortfolioMarketSyncRequest {
    pub from: Date,
    pub to: Date,
}

/// The engine MOEX ISS publishes the quotation basis and the bond schedules
/// under. `shares` and `bonds` exist under other engines too (`otc/shares`,
/// `offboard/bonds`), and those say nothing this valuation can read.
const MOEX_STOCK_ENGINE: &str = "stock";

/// One source this run would read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarketTarget {
    /// One instrument on one board of the exchange.
    Moex {
        instrument: InstrumentId,
        engine: String,
        market: String,
        board: String,
        secid: String,
        /// First day the code names this instrument.
        ///
        /// A code can belong to one security and later to another. An interval
        /// reaching further back would file the earlier security's prices under
        /// this instrument's identifier, and nothing downstream could tell.
        secid_from: Date,
    },
    /// The Central Bank's daily rate sheet, for every currency it quotes.
    CbrDaily,
    /// The Central Bank's accounting prices of precious metals, for gold.
    CbrGold,
    /// An open position no series could be named for.
    ///
    /// A target of its own rather than a silent omission: a holding that stays
    /// unvalued is the fact the caller needs, and a run that reported only its
    /// successes would look complete.
    Unresolved {
        instrument: InstrumentId,
        secid: Option<String>,
        reason: &'static str,
    },
}

/// What one source did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketTargetOutcome {
    pub target: MarketTarget,
    /// `succeeded`, `partial`, `failed` or `skipped`.
    pub status: &'static str,
    /// Rows this run published, as the market sync counts them.
    pub row_count: usize,
    /// Stable code of a partial or failed answer, and `None` otherwise.
    pub reason_code: Option<String>,
}

impl MarketTargetOutcome {
    /// The holding is of a kind the exchange does not price, so no series was
    /// owed for it in the first place.
    ///
    /// This is the one absence that does not lower the run's status: a mutual
    /// fund's unit value, a currency and a loan come from elsewhere, and a
    /// portfolio of them needs no MOEX answer at all. Every other unresolved
    /// holding — no code, an ambiguous code, no board, an unread board list —
    /// was something the run was asked for and did not deliver.
    fn is_expected_absence(&self) -> bool {
        matches!(
            &self.target,
            MarketTarget::Unresolved {
                reason: "kind_is_not_traded_on_moex",
                ..
            }
        )
    }
}

/// The whole run: one outcome per source it named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortfolioMarketSyncOutcome {
    pub targets: Vec<MarketTargetOutcome>,
}

impl PortfolioMarketSyncOutcome {
    /// The run's own status, folded from its targets.
    ///
    /// `succeeded` when every source this run had to read published, `failed`
    /// when none of them did, `partial` otherwise. A run with nothing to do is
    /// `succeeded`: the caller asked for the prices the portfolio needs and the
    /// portfolio needs none.
    ///
    /// One class of holding is not a gap: a kind the exchange does not price (a
    /// mutual fund's unit, a currency, a loan) is valued from a source of its
    /// own, so a portfolio of funds succeeds without asking MOEX anything. Every
    /// other answer that is not a publication — a source that failed, one
    /// another run holds, a board the exchange lists nothing for, a code the
    /// catalogue cannot name — keeps the run from claiming success: a holding
    /// that stayed unvalued is the fact the caller needs.
    #[must_use]
    pub fn status(&self) -> &'static str {
        let mut published = 0usize;
        let mut partial = 0usize;
        let mut unfulfilled = 0usize;
        for outcome in self
            .targets
            .iter()
            .filter(|outcome| !outcome.is_expected_absence())
        {
            match outcome.status {
                "succeeded" => published += 1,
                "partial" => partial += 1,
                // `failed`, `skipped` for a source another run holds, and
                // `skipped` for a holding no series could be named for: none of
                // them published what this run was asked for.
                _ => unfulfilled += 1,
            }
        }
        if published == 0 && partial == 0 {
            // Nothing this run owed the caller was published. A run that owed
            // nothing (an empty portfolio, or one the exchange does not price)
            // is the exception: there was nothing to publish.
            return if unfulfilled == 0 {
                "succeeded"
            } else {
                "failed"
            };
        }
        if unfulfilled > 0 || partial > 0 {
            return "partial";
        }
        "succeeded"
    }
}

/// Synchronise every open position and the currencies and metals it is valued
/// with.
pub async fn sync_portfolio_market(
    services: &AppServices,
    principal: &Principal,
    request: PortfolioMarketSyncRequest,
) -> Result<PortfolioMarketSyncOutcome, AppError> {
    if request.to < request.from {
        return Err(AppError::Invalid {
            field: "to".to_owned(),
            expected: "date no earlier than from".to_owned(),
            actual: request.to.to_string(),
        });
    }
    let events = services
        .store
        .load_events_through(principal.owner, request.to)
        .await?;
    let active = active_instruments(&events).map_err(AppError::Schedule)?;
    let instruments = services.directory.list_instruments().await?;
    let aliases = services.directory.list_aliases().await?;
    let targets = plan_targets(
        &active,
        &instruments,
        &aliases,
        &currencies(&events, &instruments, &active),
        // The copied instrument's first dated fact: the start a code the
        // catalogue states without an alias has no recorded beginning of its
        // own, and the journal's first mention is the one fact that bounds it.
        &crate::jobs::first_event_by_instrument(&events),
        request,
    );
    run_targets(services, &targets, request).await
}

/// The currencies the portfolio is valued in: every security's roles and every
/// amount the journal moves.
///
/// Rouble alone needs no rate, because the report is in roubles. Gold is read
/// from the metals sheet, which is a source of its own; every other currency
/// comes from the daily sheet, one request that carries them all.
fn currencies(
    events: &[Event],
    instruments: &[InstrumentView],
    active: &BTreeSet<InstrumentId>,
) -> BTreeSet<CurrencyCode> {
    let mut codes = BTreeSet::new();
    for instrument in instruments.iter().filter(|view| active.contains(&view.id)) {
        for code in [
            &instrument.denomination_currency,
            &instrument.settlement_currency,
            &instrument.quote_currency,
        ] {
            if let Some(code) = CurrencyCode::from_code(code) {
                codes.insert(code);
            }
        }
    }
    for event in events {
        for leg in &event.legs {
            if let Some(money) = &leg.money {
                codes.insert(money.currency());
            }
        }
    }
    codes
}

/// Which instrument holds which MOEX code on the day the run ends, and why the
/// rest cannot be named.
///
/// The same rules the daily queue applies to its own targets: two codes valid on
/// the day cannot be told apart, and a kind the exchange does not price names no
/// market. The board is not read from the catalogue here — that recorded board
/// is what the exchange's own list replaces.
fn plan_targets(
    active: &BTreeSet<InstrumentId>,
    instruments: &[InstrumentView],
    aliases: &[AliasView],
    currencies: &BTreeSet<CurrencyCode>,
    first: &BTreeMap<InstrumentId, Date>,
    request: PortfolioMarketSyncRequest,
) -> Vec<MarketTarget> {
    let mut targets = Vec::new();
    for instrument in active {
        let Some(view) = instruments.iter().find(|view| view.id == *instrument) else {
            targets.push(MarketTarget::Unresolved {
                instrument: *instrument,
                secid: None,
                reason: "instrument_not_in_catalogue",
            });
            continue;
        };
        let Some(kind) = view.kind.as_deref().and_then(InstrumentKind::from_code) else {
            targets.push(MarketTarget::Unresolved {
                instrument: *instrument,
                secid: None,
                reason: "no_instrument_kind",
            });
            continue;
        };
        let Some(market) = market_for(kind) else {
            targets.push(MarketTarget::Unresolved {
                instrument: *instrument,
                secid: None,
                reason: "kind_is_not_traded_on_moex",
            });
            continue;
        };
        let codes = codes_on(aliases, *instrument, request.to);
        let (secid, secid_from) = match codes.len() {
            1 => codes.into_iter().next().expect("exactly one code"),
            // Only a record with no MOEX code at all can be named by the ticker
            // the broker recorded beside a venue (see `moex_code`): an expired
            // alias says the code changed, and the broker's display symbol is
            // not the new one.
            0 if !has_moex_alias(aliases, *instrument) => {
                match crate::moex_code::stated_secid(view) {
                    Some(secid) => (
                        secid.to_owned(),
                        first.get(instrument).copied().unwrap_or(request.from),
                    ),
                    None => {
                        targets.push(MarketTarget::Unresolved {
                            instrument: *instrument,
                            secid: None,
                            reason: "no_moex_secid_alias",
                        });
                        continue;
                    }
                }
            }
            0 => {
                targets.push(MarketTarget::Unresolved {
                    instrument: *instrument,
                    secid: None,
                    reason: "no_moex_secid_alias",
                });
                continue;
            }
            _ => {
                targets.push(MarketTarget::Unresolved {
                    instrument: *instrument,
                    secid: None,
                    reason: "ambiguous_moex_secid_alias",
                });
                continue;
            }
        };
        // The market is a fact about the kind, and the board itself is read
        // from the source in `run_targets`: this function stays pure so the
        // naming rules are tested without a network.
        targets.push(MarketTarget::Moex {
            instrument: *instrument,
            engine: String::new(),
            market: market.to_owned(),
            board: String::new(),
            secid,
            secid_from,
        });
    }
    if currencies
        .iter()
        .any(|code| !matches!(code, CurrencyCode::Rub | CurrencyCode::Xau))
    {
        targets.push(MarketTarget::CbrDaily);
    }
    if currencies.contains(&CurrencyCode::Xau) {
        targets.push(MarketTarget::CbrGold);
    }
    targets
}

/// Whether any MOEX code was ever recorded for the instrument, valid today or
/// not.
///
/// The ticker stands in for a code the catalogue never recorded. A record whose
/// code expired says the code changed, so the display symbol is not a
/// substitute for it.
fn has_moex_alias(aliases: &[AliasView], instrument: InstrumentId) -> bool {
    aliases
        .iter()
        .any(|alias| alias.instrument == instrument && alias.namespace == "moex_secid")
}

/// The MOEX codes naming the instrument on `on`.
fn codes_on(aliases: &[AliasView], instrument: InstrumentId, on: Date) -> BTreeSet<(String, Date)> {
    aliases
        .iter()
        .filter(|alias| alias.instrument == instrument && alias.namespace == "moex_secid")
        .filter(|alias| alias.valid_from <= on && alias.valid_to.is_none_or(|end| on < end))
        .map(|alias| (alias.value.clone(), alias.valid_from))
        .collect()
}

/// Read every target, one after another, and keep each answer.
async fn run_targets(
    services: &AppServices,
    targets: &[MarketTarget],
    request: PortfolioMarketSyncRequest,
) -> Result<PortfolioMarketSyncOutcome, AppError> {
    let mut outcomes = Vec::with_capacity(targets.len());
    for target in targets {
        match target {
            MarketTarget::Unresolved {
                instrument,
                secid,
                reason,
            } => outcomes.push(skipped(*instrument, secid.as_deref(), reason)),
            MarketTarget::CbrDaily | MarketTarget::CbrGold => {
                let source = if matches!(target, MarketTarget::CbrDaily) {
                    MarketSource::CbrDaily
                } else {
                    MarketSource::CbrGold
                };
                outcomes.push(
                    run_one(
                        services,
                        target.clone(),
                        MarketSyncRequest {
                            source,
                            from: request.from,
                            to: request.to,
                        },
                    )
                    .await,
                );
            }
            MarketTarget::Moex {
                instrument,
                market,
                secid,
                secid_from,
                ..
            } => {
                // The code names this instrument only from `secid_from`: a
                // request reaching further back would file another security's
                // prices here.
                let from = request.from.max(*secid_from);
                let window = PortfolioMarketSyncRequest {
                    from,
                    to: request.to,
                };
                match boards(services, secid, MOEX_STOCK_ENGINE, market, window).await {
                    Ok(boards) if boards.is_empty() => {
                        outcomes.push(skipped(*instrument, Some(secid), "no_board_in_market"))
                    }
                    Ok(boards) => {
                        for board in boards {
                            let target = MarketTarget::Moex {
                                instrument: *instrument,
                                engine: board.engine.clone(),
                                market: board.market.clone(),
                                board: board.board.clone(),
                                secid: secid.clone(),
                                secid_from: *secid_from,
                            };
                            let request_for_board = MarketSyncRequest {
                                source: MarketSource::Moex {
                                    engine: board.engine,
                                    market: board.market,
                                    board: board.board,
                                    secid: secid.clone(),
                                    instrument: *instrument,
                                },
                                from,
                                to: request.to,
                            };
                            outcomes.push(run_one(services, target, request_for_board).await);
                        }
                    }
                    // The exchange was asked and did not answer: that is a
                    // failure of this source, not a holding to leave out.
                    Err(reason) => outcomes.push(failed(
                        *instrument,
                        MOEX_STOCK_ENGINE,
                        market,
                        secid,
                        *secid_from,
                        reason,
                    )),
                }
            }
        }
    }
    Ok(PortfolioMarketSyncOutcome { targets: outcomes })
}

/// A holding no series could be named for: a rule of ours refused it, and no
/// source was asked.
fn skipped(
    instrument: InstrumentId,
    secid: Option<&str>,
    reason: &'static str,
) -> MarketTargetOutcome {
    MarketTargetOutcome {
        target: MarketTarget::Unresolved {
            instrument,
            secid: secid.map(str::to_owned),
            reason,
        },
        status: "skipped",
        row_count: 0,
        reason_code: Some(reason.to_owned()),
    }
}

/// A source that was asked and did not answer.
///
/// The exchange being unreachable, or its board list being unreadable, is a
/// failed read of a source — not a holding this run chose to leave out. Naming
/// it `skipped` folded it out of the run's status and let a portfolio whose
/// securities all failed the board lookup answer `succeeded` beside one CBR
/// sheet.
fn failed(
    instrument: InstrumentId,
    engine: &str,
    market: &str,
    secid: &str,
    secid_from: Date,
    reason: &'static str,
) -> MarketTargetOutcome {
    MarketTargetOutcome {
        target: MarketTarget::Moex {
            instrument,
            engine: engine.to_owned(),
            market: market.to_owned(),
            // No board was named: the list naming it is what failed.
            board: String::new(),
            secid: secid.to_owned(),
            secid_from,
        },
        status: "failed",
        row_count: 0,
        reason_code: Some(reason.to_owned()),
    }
}

/// Ask the exchange where the security is listed over the interval.
///
/// The answer is one board in the ordinary case. A security that moved boards
/// answers with each board for the days that board carried it, so the caller
/// reads every element — that is the difference between a fund priced since its
/// move and a fund with half its history missing.
///
/// The refusal code names what the exchange said or what could not be read,
/// never a board this code invented.
async fn boards(
    services: &AppServices,
    secid: &str,
    engine: &str,
    market: &str,
    window: PortfolioMarketSyncRequest,
) -> Result<Vec<MoexBoard>, &'static str> {
    let response = services
        .http
        .send(boards_request(secid))
        .await
        .map_err(|_| "board_lookup_failed")?;
    if !(200..300).contains(&response.status) {
        return Err("board_lookup_failed");
    }
    let parsed = parse_boards(&response.body).map_err(|_| "board_lookup_unreadable")?;
    Ok(resolve_boards(
        &parsed,
        engine,
        market,
        window.from,
        window.to,
    ))
}

/// Run one source and fold its answer, or its refusal, into one outcome.
async fn run_one(
    services: &AppServices,
    target: MarketTarget,
    request: MarketSyncRequest,
) -> MarketTargetOutcome {
    match sync_market_with_services(services, request).await {
        Ok(outcome) => MarketTargetOutcome {
            target,
            status: outcome.status(),
            row_count: outcome.rows,
            reason_code: outcome.reason_code.map(str::to_owned),
        },
        // A series another run holds is waiting, not failing: the next call
        // after that lease is worth making.
        Err(AppError::SyncInProgress { .. }) => MarketTargetOutcome {
            target,
            status: "skipped",
            row_count: 0,
            reason_code: Some("sync_in_progress".to_owned()),
        },
        Err(error) => MarketTargetOutcome {
            target,
            status: "failed",
            row_count: 0,
            reason_code: Some(error.code().to_owned()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::InstrumentView;
    use iaam_core::instrument::InstrumentMetadata;
    use time::macros::date;

    fn instrument(id: InstrumentId, kind: &str, currency: &str) -> InstrumentView {
        InstrumentView {
            id,
            kind: Some(kind.to_owned()),
            symbol: "X".to_owned(),
            title: "X".to_owned(),
            denomination_currency: currency.to_owned(),
            settlement_currency: currency.to_owned(),
            quote_currency: currency.to_owned(),
            metadata: Some(InstrumentMetadata {
                board: Some("SPBRU".to_owned()),
                ..Default::default()
            }),
            blocked_tca_flag: false,
        }
    }

    fn alias(instrument: InstrumentId, code: &str) -> AliasView {
        AliasView {
            namespace: "moex_secid".to_owned(),
            value: code.to_owned(),
            instrument,
            valid_from: date!(2026 - 01 - 01),
            valid_to: None,
        }
    }

    fn request() -> PortfolioMarketSyncRequest {
        PortfolioMarketSyncRequest {
            from: date!(2026 - 08 - 20),
            to: date!(2026 - 08 - 21),
        }
    }

    fn outcome(status: &'static str, target: MarketTarget) -> MarketTargetOutcome {
        MarketTargetOutcome {
            target,
            status,
            row_count: 0,
            reason_code: None,
        }
    }

    #[test]
    fn a_rouble_portfolio_needs_no_rate_and_a_metal_one_needs_the_metals_sheet() {
        let share = InstrumentId::new_random();
        let gold = InstrumentId::new_random();
        let active = BTreeSet::from([share, gold]);
        let instruments = [
            instrument(share, "share", "RUB"),
            instrument(gold, "currency", "XAU"),
        ];
        let aliases = [alias(share, "SBER")];
        let mut codes = BTreeSet::new();
        codes.insert(CurrencyCode::Rub);
        codes.insert(CurrencyCode::Xau);
        let targets = plan_targets(
            &active,
            &instruments,
            &aliases,
            &codes,
            &BTreeMap::new(),
            request(),
        );
        assert!(
            targets.contains(&MarketTarget::CbrGold),
            "a metal account is valued at the Central Bank's accounting price: {targets:?}"
        );
        assert!(
            !targets.contains(&MarketTarget::CbrDaily),
            "gold has a sheet of its own: the daily sheet quotes no metal: {targets:?}"
        );
    }

    #[test]
    fn a_currency_other_than_the_rouble_needs_the_daily_sheet() {
        let bond = InstrumentId::new_random();
        let active = BTreeSet::from([bond]);
        let instruments = [instrument(bond, "bond", "USD")];
        let aliases = [alias(bond, "XS0000000000")];
        let mut codes = BTreeSet::new();
        codes.insert(CurrencyCode::Usd);
        let targets = plan_targets(
            &active,
            &instruments,
            &aliases,
            &codes,
            &BTreeMap::new(),
            request(),
        );
        assert!(
            targets.contains(&MarketTarget::CbrDaily),
            "a dollar position is only worth roubles at an official rate: {targets:?}"
        );
        assert!(!targets.contains(&MarketTarget::CbrGold), "{targets:?}");
    }

    #[test]
    fn a_security_is_named_with_its_kind_s_market_and_no_board_of_this_side() {
        let bond = InstrumentId::new_random();
        let active = BTreeSet::from([bond]);
        let instruments = [instrument(bond, "bond", "RUB")];
        let aliases = [alias(bond, "SU0000TEST01")];
        let targets = plan_targets(
            &active,
            &instruments,
            &aliases,
            &BTreeSet::from([CurrencyCode::Rub]),
            &BTreeMap::new(),
            request(),
        );
        assert_eq!(
            targets,
            vec![MarketTarget::Moex {
                instrument: bond,
                engine: String::new(),
                market: "bonds".to_owned(),
                board: String::new(),
                secid: "SU0000TEST01".to_owned(),
                secid_from: date!(2026 - 01 - 01),
            }]
        );
    }

    /// The live acceptance of `v0.1.13`: every instrument the broker imports
    /// carries a ticker and a venue and no `moex_secid` alias, and the run
    /// skipped all 13 of them. The ticker beside a venue is the code.
    #[test]
    fn a_broker_imported_instrument_is_named_by_its_recorded_ticker() {
        let fund = InstrumentId::new_random();
        let active = BTreeSet::from([fund]);
        let mut view = instrument(fund, "etf", "RUB");
        view.symbol = "LQDT".to_owned();
        let first = BTreeMap::from([(fund, date!(2026 - 11 - 15))]);
        let targets = plan_targets(
            &active,
            &[view],
            &[],
            &BTreeSet::from([CurrencyCode::Rub]),
            &first,
            request(),
        );
        assert_eq!(
            targets,
            vec![MarketTarget::Moex {
                instrument: fund,
                engine: String::new(),
                market: "shares".to_owned(),
                board: String::new(),
                secid: "LQDT".to_owned(),
                // Nothing recorded when the code began naming the instrument:
                // the first dated fact is the interval's beginning.
                secid_from: date!(2026 - 11 - 15),
            }]
        );
    }

    /// An instrument with no alias and no venue is not known to be listed, so
    /// the run names it rather than taking its symbol for an exchange code.
    #[test]
    fn an_instrument_with_no_venue_and_no_alias_is_named_as_unresolved() {
        let unknown = InstrumentId::new_random();
        let active = BTreeSet::from([unknown]);
        let mut view = instrument(unknown, "share", "RUB");
        view.metadata = None;
        let targets = plan_targets(
            &active,
            &[view],
            &[],
            &BTreeSet::from([CurrencyCode::Rub]),
            &BTreeMap::new(),
            request(),
        );
        let MarketTarget::Unresolved { reason, .. } = &targets[0] else {
            panic!("no code names no series: {targets:?}");
        };
        assert_eq!(*reason, "no_moex_secid_alias");
    }

    /// A ticker can name another security before the day it became this one's:
    /// the planned target keeps that day, so the run can start no earlier.
    #[test]
    fn the_plan_keeps_the_day_the_code_became_this_instrument_s() {
        let share = InstrumentId::new_random();
        let active = BTreeSet::from([share]);
        let instruments = [instrument(share, "share", "RUB")];
        let mut later = alias(share, "SBER");
        later.valid_from = date!(2026 - 08 - 01);
        let targets = plan_targets(
            &active,
            &instruments,
            &[later],
            &BTreeSet::from([CurrencyCode::Rub]),
            &BTreeMap::new(),
            request(),
        );
        let MarketTarget::Moex { secid_from, .. } = &targets[0] else {
            panic!("a share with one code is a MOEX target: {targets:?}");
        };
        assert_eq!(*secid_from, date!(2026 - 08 - 01));
    }

    #[test]
    fn two_codes_valid_on_the_day_are_refused_rather_than_guessed_between() {
        let share = InstrumentId::new_random();
        let active = BTreeSet::from([share]);
        let instruments = [instrument(share, "share", "RUB")];
        let aliases = [alias(share, "SBER"), alias(share, "SBERP")];
        let targets = plan_targets(
            &active,
            &instruments,
            &aliases,
            &BTreeSet::from([CurrencyCode::Rub]),
            &BTreeMap::new(),
            request(),
        );
        let MarketTarget::Unresolved { reason, .. } = &targets[0] else {
            panic!("an ambiguous code names no series: {targets:?}");
        };
        assert_eq!(*reason, "ambiguous_moex_secid_alias");
    }

    #[test]
    fn a_run_reports_success_only_when_everything_it_was_asked_for_published() {
        let succeeded = || outcome("succeeded", MarketTarget::CbrDaily);
        let failed = || outcome("failed", MarketTarget::CbrGold);
        let held = || outcome("skipped", MarketTarget::CbrGold);
        let partial = || outcome("partial", MarketTarget::CbrDaily);
        let unresolved = |reason| {
            outcome(
                "skipped",
                MarketTarget::Unresolved {
                    instrument: InstrumentId::new_random(),
                    secid: None,
                    reason,
                },
            )
        };
        let fold = |targets| PortfolioMarketSyncOutcome { targets }.status();
        assert_eq!(fold(Vec::new()), "succeeded");
        assert_eq!(fold(vec![succeeded(), succeeded()]), "succeeded");
        assert_eq!(fold(vec![succeeded(), failed()]), "partial");
        assert_eq!(fold(vec![failed(), failed()]), "failed");
        assert_eq!(fold(vec![partial()]), "partial");
        assert_eq!(
            fold(vec![unresolved("no_moex_secid_alias")]),
            "failed",
            "nothing the caller holds was priced"
        );
        assert_eq!(
            fold(vec![unresolved("no_moex_secid_alias"), succeeded()]),
            "partial",
            "a holding left unvalued keeps the run from claiming success"
        );
        assert_eq!(
            fold(vec![unresolved("no_board_in_market"), succeeded()]),
            "partial",
            "the exchange named no board for a held security"
        );
        assert_eq!(
            fold(vec![held(), succeeded()]),
            "partial",
            "a source another run holds was not read"
        );
        assert_eq!(
            fold(vec![unresolved("kind_is_not_traded_on_moex")]),
            "succeeded",
            "a fund's unit is not the exchange's to price: nothing was owed"
        );
        assert_eq!(
            fold(vec![
                unresolved("kind_is_not_traded_on_moex"),
                unresolved("kind_is_not_traded_on_moex")
            ]),
            "succeeded"
        );
        assert_eq!(
            fold(vec![unresolved("kind_is_not_traded_on_moex"), succeeded()]),
            "succeeded"
        );
    }
}
