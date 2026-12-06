//! The MOEX code an instrument states for itself, when the catalogue holds no
//! `moex_secid` alias for it.
//!
//! An alias is the identity of an external code, and it is what the market sync
//! reads first. Broker imports have never written one: they record the ticker
//! the broker prints as `symbol` and the venue it named in the instrument's
//! metadata, so a catalogue filled by live imports holds every security under
//! `symbol` alone. The acceptance of `v0.1.13` showed what that costs — the
//! portfolio run skipped 13 of 13 positions with `no_moex_secid_alias` and never
//! asked the exchange (`ALX-2969`).
//!
//! The ticker of a security at a venue is the code the exchange trades it
//! under, on MOEX as on every other venue. What turns that from a guess into a
//! fact is the venue recorded beside it: an instrument the broker placed at
//! neither a MIC nor a board is not known to be listed anywhere, and no code is
//! taken from it — a symbol borrowed for an unlisted instrument would file
//! another security's prices under this one.
//!
//! The code is not recorded here. An alias carries an interval of validity and
//! the source that stated it, and neither is known for a code inferred from a
//! ticker: the day it began naming this instrument is the exchange's fact, and
//! a sync may not invent one. The interval the series starts from is the
//! instrument's first dated fact, which is the journal's own answer.

use iaam_market::moex::SecId;

use crate::ports::InstrumentView;

/// The MOEX code the catalogue states for this instrument through its symbol
/// and venue, when no `moex_secid` alias names one.
///
/// `None` means the catalogue says nothing that could be a MOEX code: no venue
/// was recorded, or the symbol could not be one at all.
#[must_use]
pub fn stated_secid(instrument: &InstrumentView) -> Option<&str> {
    let metadata = instrument.metadata.as_ref()?;
    let listed = metadata
        .mic
        .as_deref()
        .is_some_and(|mic| !mic.trim().is_empty())
        || metadata
            .board
            .as_deref()
            .is_some_and(|board| !board.trim().is_empty());
    if !listed {
        return None;
    }
    let code = instrument.symbol.trim();
    // The same shape a recorded code must have: a string that could not be an
    // ISS security code is refused here rather than sent as a path segment.
    SecId::new(code).ok().map(|_| code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use iaam_core::ids::InstrumentId;
    use iaam_core::instrument::InstrumentMetadata;

    fn instrument(symbol: &str, mic: Option<&str>, board: Option<&str>) -> InstrumentView {
        InstrumentView {
            id: InstrumentId::new_random(),
            kind: Some("share".to_owned()),
            symbol: symbol.to_owned(),
            title: "Invented".to_owned(),
            denomination_currency: "RUB".to_owned(),
            settlement_currency: "RUB".to_owned(),
            quote_currency: "RUB".to_owned(),
            metadata: Some(InstrumentMetadata {
                mic: mic.map(str::to_owned),
                board: board.map(str::to_owned),
                lot: None,
                price_decimals: None,
            }),
            blocked_tca_flag: false,
        }
    }

    #[test]
    fn a_ticker_beside_a_venue_is_the_code_the_exchange_trades() {
        // The live shape: T-Invest records the ticker and the class code as a
        // board, and no `moex_secid` alias at all.
        assert_eq!(
            stated_secid(&instrument("LQDT", None, Some("TQBR"))),
            Some("LQDT")
        );
        // Finam records the MIC instead.
        assert_eq!(
            stated_secid(&instrument("SBER", Some("MISX"), None)),
            Some("SBER")
        );
    }

    #[test]
    fn a_symbol_with_no_venue_names_no_exchange_code() {
        assert_eq!(stated_secid(&instrument("AAPL", None, None)), None);
        let mut empty = instrument("SBER", Some("  "), Some(""));
        assert_eq!(stated_secid(&empty), None);
        empty.metadata = None;
        assert_eq!(stated_secid(&empty), None);
    }

    #[test]
    fn a_symbol_that_could_not_be_a_code_is_refused() {
        assert_eq!(stated_secid(&instrument("SBE/R", None, Some("TQBR"))), None);
        assert_eq!(stated_secid(&instrument("  ", None, Some("TQBR"))), None);
    }
}
