//! The MOEX code an instrument states for itself, when the catalogue holds no
//! `moex_secid` alias for it.
//!
//! An alias is the identity of an external code, and it is what the market sync
//! reads first. Broker imports have never written one: they record the ticker
//! the broker prints as `symbol`, so a catalogue filled by live imports holds
//! every security under `symbol` alone. The acceptance of `v0.1.13` showed what
//! that costs — the portfolio run skipped 13 of 13 positions with
//! `no_moex_secid_alias` and never asked the exchange (`ALX-2969`).
//!
//! **A ticker is a candidate, never a fact.** The same spelling means different
//! securities on different venues — `T` is AT&T on the NYSE and Т-Технологии on
//! MOEX — and a broker records its own venue beside the ticker (`SPBXM`, `XNYS`,
//! `OTC`), not MOEX's. Taking the symbol for a MOEX code and trusting the
//! exchange's answer for it would file one company's prices under another's
//! identifier, and nothing downstream could tell.
//!
//! So the candidate is confirmed by the one fact that survives a ticker
//! collision: the instrument's ISIN, which every broker import records as an
//! alias, against the ISIN the exchange states for that code. The confirmation
//! costs no extra request — `iss/securities/{secid}.json` answers the
//! description beside the boards — and it is what the callers do with the
//! candidate this module returns.
//!
//! Nothing here reads `metadata`: a catalogue entry recorded before the
//! metadata column existed has none, and its ISIN is the fact that matters. The
//! code is not recorded as an alias either: an alias carries the day the code
//! began naming the instrument and the source that stated it, and neither is
//! known for a code inferred from a ticker.

use iaam_market::moex::SecId;

use crate::ports::InstrumentView;

/// The MOEX code this instrument's ticker could name, to be confirmed against
/// the exchange's own ISIN before any price is filed under it.
///
/// `None` means the symbol could not be an ISS security code at all.
#[must_use]
pub fn ticker_candidate(instrument: &InstrumentView) -> Option<&str> {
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

    fn instrument(symbol: &str, metadata: Option<InstrumentMetadata>) -> InstrumentView {
        InstrumentView {
            id: InstrumentId::new_random(),
            kind: Some("share".to_owned()),
            symbol: symbol.to_owned(),
            title: "Invented".to_owned(),
            denomination_currency: "RUB".to_owned(),
            settlement_currency: "RUB".to_owned(),
            quote_currency: "RUB".to_owned(),
            metadata,
            blocked_tca_flag: false,
        }
    }

    #[test]
    fn a_ticker_is_a_candidate_whether_or_not_metadata_was_recorded() {
        assert_eq!(ticker_candidate(&instrument("LQDT", None)), Some("LQDT"));
        assert_eq!(
            ticker_candidate(&instrument(
                "SBER",
                Some(InstrumentMetadata {
                    mic: Some("MISX".to_owned()),
                    board: Some("TQBR".to_owned()),
                    lot: None,
                    price_decimals: None,
                })
            )),
            Some("SBER"),
            "an entry recorded before the metadata column has no venue, and its ISIN is what confirms it"
        );
    }

    #[test]
    fn a_symbol_that_could_not_be_a_code_is_refused() {
        assert_eq!(ticker_candidate(&instrument("SBE/R", None)), None);
        assert_eq!(ticker_candidate(&instrument("  ", None)), None);
    }
}
