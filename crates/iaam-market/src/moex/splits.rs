//! MOEX ISS stock splits: the exchange's published split and consolidation
//! register.
//!
//! The register is one whole answer. The endpoint takes no page offset and the
//! verified response carries no cursor block, so a parsed register is either
//! everything the exchange published or a refusal — there is no “first page of
//! a split list”. Treating a partial register as whole would leave a position
//! unadjusted with nothing later able to tell it apart from a security that
//! never split.
//!
//! Each row is an exchange ratio: `before` old securities became `after` new
//! ones on `tradedate`. A forward split (`before < after`, `PLZL` 1→10 on
//! 2025-03-27) grows a position; a consolidation (`before > after`, `VTBR`
//! 5000→1 on 2024-07-15) shrinks it and may leave a fraction.
//!
//! This module describes the request, parses the answer and validates the
//! register. It does not decide what a ratio does to a lot: that is journal
//! and projection policy, which lives in the core.

use iaam_core::event::corporate_action::SplitRatio;
use iaam_http::{Destination, HttpRequest};
use serde_json::Value;
use time::Date;

use super::parse::{column_names, index_of, parse_date};
use crate::error::MarketError;
use crate::observation::ObservedAt;

/// Path of the public splits register.
///
/// /statistics/, not /iss/history/…: the register is exchange statistics about
/// securities, not a series for one board, so it names no engine market board
/// and no security in its path.
pub const SPLITS_PATH: &str = "/iss/statistics/engines/stock/splits.json";

/// Request the whole published splits register.
///
/// `iss.meta=off` drops the per-column metadata the same `parse` treats as
/// optional anyway; asking for it would only enlarge the answer.
#[must_use]
pub fn splits_request() -> HttpRequest {
    HttpRequest::get(Destination::MoexIss, SPLITS_PATH).with_query("iss.meta", "off")
}

/// Security code on the venue, exactly as the exchange prints it.
///
/// A newtype rather than a `String`: this code is the only thing tying a
/// register row to an instrument, and it reaches both a path and a lookup.
/// A code holding whitespace is not a narrower spelling of a valid one — it is
/// a different string, and it must fail here rather than silently match
/// nothing.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SecId(String);

impl SecId {
    /// Validate an exchange security code.
    ///
    /// The shape is the one the verified register actually prints, not an
    /// invented vocabulary: `PLZL`, `T`, `VTBR`, `FXRU`, and the hyphen forms
    /// `BKNG-RM` and `NVDA-RM`, as well as the twelve-character codes
    /// (`RU000A0JP799`). What is refused is what could not be a code at all:
    /// an empty string, whitespace, and `/` — the last two would silently miss
    /// a lookup or split a path. `before` and `after` mean a ratio only
    /// together with a code, so a string that cannot be a code is refused
    /// instead of stored.
    pub fn new(code: &str) -> Result<Self, MarketError> {
        if code.is_empty() || !code.chars().all(|c| c.is_ascii_graphic() && c != '/') {
            return Err(MarketError::Malformed(format!(
                "security code {code:?} is not an ISS secid"
            )));
        }
        Ok(Self(code.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl core::fmt::Display for SecId {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// One exchange split or consolidation.
///
/// The fields are private and no public constructor takes a ratio: `before`
/// and `after` are positive by construction, so a row that would mean “zero
/// securities” or a negative count can never become a fact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StockSplit {
    secid: SecId,
    trade_date: Date,
    ratio: SplitRatio,
    raw_row: String,
    observed_at: ObservedAt,
}

impl StockSplit {
    /// The security the ratio applies to.
    #[must_use]
    pub fn secid(&self) -> &SecId {
        &self.secid
    }

    /// Exchange date of the ratio: the day the security trades in its new
    /// quantity.
    #[must_use]
    pub fn trade_date(&self) -> Date {
        self.trade_date
    }

    /// Securities held before the exchange date, per one old unit.
    #[must_use]
    pub fn before(&self) -> u32 {
        self.ratio.before()
    }

    /// Securities held on the exchange date, per one old unit.
    #[must_use]
    pub fn after(&self) -> u32 {
        self.ratio.after()
    }

    /// The row as supplied, including its unreduced terms.
    #[must_use]
    pub fn raw_row(&self) -> &str {
        &self.raw_row
    }

    #[must_use]
    pub const fn ratio(&self) -> SplitRatio {
        self.ratio
    }

    /// When the register was read. Assigned by the system, never taken from
    /// the response: the register has no observation time of its own, and a
    /// source-owned clock would make the knowledge axis forgeable.
    #[must_use]
    pub fn observed_at(&self) -> ObservedAt {
        self.observed_at
    }

    /// The position grows: one old security became more than one.
    #[must_use]
    pub fn is_forward(&self) -> bool {
        self.after() > self.before()
    }

    /// The position shrinks: one old security became a fraction of one, so a
    /// holding may not divide evenly.
    #[must_use]
    pub fn is_consolidation(&self) -> bool {
        self.after() < self.before()
    }
}

/// Parse the whole splits register.
///
/// Refusals, rather than skipped rows, for anything that would make the
/// register mean something other than what the exchange published:
///
/// * a missing block or column — the answer is not this register;
/// * a non-integer, zero or negative ratio — the contract carries integers,
///   and zero would erase a position;
/// * an identity ratio (`before == after`) — a fact that changes no units is
///   not a split, and recording one would replay as an effect it never had;
/// * two different ratios for one security and date — the register would
///   disagree with itself, and picking one silently would decide an ambiguity
///   that belongs to the source;
/// * a malformed row or date.
///
/// Rows that repeat one fact exactly are one fact, not two applications.
/// Columns the contract may add are ignored: reading by name, never by
/// position, is what keeps a new column from turning a count into a date.
/// The result is ordered by exchange date and security, so a caller applies
/// ratios in one deterministic order whatever the response's own ordering.
pub fn parse_splits(body: &str, observed_at: ObservedAt) -> Result<Vec<StockSplit>, MarketError> {
    let root: Value =
        serde_json::from_str(body).map_err(|error| MarketError::Malformed(error.to_string()))?;
    let block = root
        .get("splits")
        .ok_or_else(|| MarketError::Malformed("missing block splits".to_owned()))?;
    let names = column_names(block)?;
    if names
        .iter()
        .collect::<std::collections::BTreeSet<_>>()
        .len()
        != names.len()
    {
        return Err(MarketError::Malformed("duplicate splits column".to_owned()));
    }
    let column = |name: &str| {
        index_of(&names, name)
            .ok_or_else(|| MarketError::Malformed(format!("splits.columns has no {name}")))
    };
    let trade_date = column("tradedate")?;
    let secid = column("secid")?;
    let before = column("before")?;
    let after = column("after")?;
    let rows = block
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| MarketError::Malformed("missing splits.data".to_owned()))?;

    let mut register: std::collections::BTreeMap<(Date, SecId), StockSplit> =
        std::collections::BTreeMap::new();
    for raw in rows {
        let row = raw
            .as_array()
            .ok_or_else(|| MarketError::Malformed("splits.data row is not an array".to_owned()))?;
        if row.len() != names.len() {
            return Err(MarketError::Malformed(
                "splits row width differs from columns".to_owned(),
            ));
        }
        let field = |index: usize, name: &str| {
            row.get(index)
                .ok_or_else(|| MarketError::Malformed(format!("splits row is missing {name}")))
        };
        let date = parse_date(
            field(trade_date, "tradedate")?
                .as_str()
                .ok_or_else(|| MarketError::Malformed("tradedate is not a string".to_owned()))?,
        )?;
        let code = SecId::new(
            field(secid, "secid")?
                .as_str()
                .ok_or_else(|| MarketError::Malformed("secid is not a string".to_owned()))?,
        )?;
        let before = ratio(field(before, "before")?, "before")?;
        let after = ratio(field(after, "after")?, "after")?;
        let ratio = SplitRatio::new(before, after).ok_or_else(|| {
            MarketError::Malformed(format!(
                "splits row {code} at {date} has the identity ratio {before}->{after}"
            ))
        })?;
        match register.entry((date, code.clone())) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(StockSplit {
                    secid: code,
                    trade_date: date,
                    ratio,
                    raw_row: raw.to_string(),
                    observed_at,
                });
            }
            std::collections::btree_map::Entry::Occupied(entry) if entry.get().ratio == ratio => {}
            std::collections::btree_map::Entry::Occupied(entry) => {
                let known = entry.get();
                return Err(MarketError::Malformed(format!(
                    "splits disagree on {code} at {date}: {}->{} and {before}->{after}",
                    known.before(),
                    known.after()
                )));
            }
        }
    }
    Ok(register.into_values().collect())
}

/// One positive integer side of a ratio.
///
/// `as_u64` rather than `as_i64`: a JSON number that is negative, fractional
/// or written as a string is not a count the contract carries, and each of
/// those would otherwise reach a position as a number it never held.
fn ratio(value: &Value, column: &str) -> Result<u32, MarketError> {
    let count = value
        .as_u64()
        .ok_or_else(|| MarketError::Malformed(format!("column {column} is not a whole number")))?;
    let count = u32::try_from(count).map_err(|_| {
        MarketError::Malformed(format!(
            "column {column} exceeds {count_max}",
            count_max = u32::MAX
        ))
    })?;
    if count == 0 {
        return Err(MarketError::Malformed(format!(
            "column {column} is zero: a ratio of zero erases a position"
        )));
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use iaam_http::HttpMethod;
    use iaam_http::trust::{Anchors, RUSSIAN_TRUSTED_ROOT_CA_PEM};
    use time::macros::{date, datetime};

    /// Verified response of the public endpoint, recorded 2026-12-04:
    /// 58 rows, `columns` = tradedate, secid, before, after.
    const REGISTER: &str =
        include_str!("../../../../tests/fixtures/market/moex-iss-stock-splits.json");

    fn observed() -> ObservedAt {
        ObservedAt(datetime!(2026 - 12 - 04 12:40:00 UTC))
    }

    fn body(columns: &str, rows: &str) -> String {
        format!(r#"{{"splits":{{"columns":[{columns}],"data":[{rows}]}}}}"#)
    }

    fn single(secid: &str, tradedate: &str, before: &str, after: &str) -> String {
        body(
            r#""tradedate","secid","before","after""#,
            &format!(r#"["{tradedate}","{secid}",{before},{after}]"#),
        )
    }

    fn parsed(splits: &str) -> Result<Vec<StockSplit>, MarketError> {
        parse_splits(splits, observed())
    }

    #[test]
    fn the_request_asks_the_register_for_one_whole_answer() {
        let request = splits_request();
        let url = request.url();
        assert_eq!(request.method(), HttpMethod::Get);
        assert!(
            url.contains("/statistics/engines/stock/splits.json"),
            "{url}"
        );
        assert!(url.contains("iss.meta=off"), "{url}");
    }

    #[test]
    fn the_register_goes_to_the_pinned_moex_destination() {
        // The pinned root is what makes the answer trustworthy; a request that
        // left for web roots would accept a chain the exchange does not use.
        assert_eq!(
            crate::moex::splits_request().destination(),
            Destination::MoexIss
        );
        assert_eq!(
            Destination::MoexIss.anchors(),
            Anchors::Pinned(RUSSIAN_TRUSTED_ROOT_CA_PEM)
        );
    }

    #[test]
    fn the_verified_register_parses_both_example_cases() {
        let splits = parsed(REGISTER).expect("the recorded register parses");
        let find = |secid: &str, tradedate: Date| {
            splits
                .iter()
                .find(|split| split.secid().as_str() == secid && split.trade_date() == tradedate)
                .unwrap_or_else(|| panic!("{secid} at {tradedate}"))
        };
        let plzl = find("PLZL", date!(2025 - 03 - 27));
        assert_eq!((plzl.before(), plzl.after()), (1, 10));
        assert!(plzl.is_forward() && !plzl.is_consolidation());

        let t = find("T", date!(2026 - 04 - 17));
        assert_eq!((t.before(), t.after()), (1, 10));

        let vtbr = find("VTBR", date!(2024 - 07 - 15));
        assert_eq!((vtbr.before(), vtbr.after()), (5000, 1));
        assert!(vtbr.is_consolidation() && !vtbr.is_forward());
    }

    #[test]
    fn the_verified_register_holds_every_published_row() {
        // 58 rows on the recording date. A parser that silently dropped a row
        // would still answer “58 minus one”, and nothing downstream could tell
        // that a split is missing.
        assert_eq!(parsed(REGISTER).expect("parses").len(), 58);
    }

    #[test]
    fn one_security_may_split_twice_on_different_days() {
        // FXRU has two rows with different dates in the verified register.
        let splits = parsed(REGISTER).expect("parses");
        let fxru: Vec<_> = splits
            .iter()
            .filter(|split| split.secid().as_str() == "FXRU")
            .map(StockSplit::trade_date)
            .collect();
        assert_eq!(fxru.len(), 2, "{fxru:?}");
        assert_ne!(fxru[0], fxru[1]);
    }

    #[test]
    fn the_ratios_come_out_in_one_deterministic_order() {
        let splits = parsed(REGISTER).expect("parses");
        let mut sorted = splits.clone();
        sorted.sort_by_key(|split| (split.trade_date(), split.secid().as_str().to_owned()));
        assert_eq!(splits, sorted);
    }

    #[test]
    fn the_knowledge_time_comes_from_the_caller() {
        let splits = parsed(REGISTER).expect("parses");
        assert!(splits.iter().all(|split| split.observed_at() == observed()));
    }

    #[test]
    fn a_fractional_ratio_is_refused() {
        // The contract carries whole counts; 1.5 is another kind of fact.
        assert!(matches!(
            parsed(&single("PLZL", "2025-03-27", "1.5", "10")),
            Err(MarketError::Malformed(_))
        ));
    }

    #[test]
    fn a_ratio_written_as_a_string_is_refused() {
        assert!(matches!(
            parsed(&single("PLZL", "2025-03-27", r#""1""#, "10")),
            Err(MarketError::Malformed(_))
        ));
    }

    #[test]
    fn a_zero_or_negative_side_of_the_ratio_is_refused() {
        for (before, after) in [("0", "10"), ("1", "0"), ("-1", "10"), ("1", "-10")] {
            let answer = parsed(&single("PLZL", "2025-03-27", before, after));
            assert!(
                matches!(answer, Err(MarketError::Malformed(_))),
                "{before}->{after}: {answer:?}"
            );
        }
    }

    #[test]
    fn an_identity_ratio_is_refused() {
        let answer = parsed(&single("PLZL", "2025-03-27", "10", "10"));
        assert!(
            matches!(&answer, Err(MarketError::Malformed(message)) if message.contains("identity")),
            "{answer:?}"
        );
    }

    #[test]
    fn a_row_with_a_null_ratio_is_refused() {
        assert!(matches!(
            parsed(&single("PLZL", "2025-03-27", "null", "10")),
            Err(MarketError::Malformed(_))
        ));
    }

    #[test]
    fn a_missing_required_column_is_refused() {
        // Without `after` the register would still look complete: every row
        // parses as a forward split of an unknown size.
        let answer = parsed(&body(
            r#""tradedate","secid","before""#,
            r#"["2025-03-27","PLZL",1]"#,
        ));
        assert!(
            matches!(&answer, Err(MarketError::Malformed(message)) if message.contains("after")),
            "{answer:?}"
        );
    }

    #[test]
    fn a_row_shorter_than_the_header_is_refused() {
        assert!(matches!(
            parsed(&body(
                r#""tradedate","secid","before","after""#,
                r#"["2025-03-27","PLZL",1]"#,
            )),
            Err(MarketError::Malformed(_))
        ));
    }

    #[test]
    fn an_invalid_date_is_refused() {
        assert!(matches!(
            parsed(&single("PLZL", "27.03.2025", "1", "10")),
            Err(MarketError::Malformed(_))
        ));
    }

    #[test]
    fn a_hyphenated_code_is_a_code() {
        // The verified register prints `BKNG-RM` and `NVDA-RM`: a validator that
        // accepted only letters and digits would have refused the whole
        // register over rows it never needed to apply.
        assert!(SecId::new("NVDA-RM").is_ok());
        assert!(SecId::new("RU000A0JP799").is_ok());
        assert!(SecId::new("T").is_ok());
    }

    #[test]
    fn a_code_that_is_not_a_secid_is_refused() {
        for code in ["", "PL ZL", " PLZL", "PLZL/1"] {
            let answer = parsed(&single(code, "2025-03-27", "1", "10"));
            assert!(
                matches!(answer, Err(MarketError::Malformed(_))),
                "{code:?}: {answer:?}"
            );
        }
    }

    #[test]
    fn two_different_ratios_for_one_security_and_day_are_refused() {
        // Applying either would silently pick one; the register, not the
        // parser, has to settle that.
        let answer = parsed(&body(
            r#""tradedate","secid","before","after""#,
            r#"["2025-03-27","PLZL",1,10],["2025-03-27","PLZL",1,5]"#,
        ));
        assert!(
            matches!(&answer, Err(MarketError::Malformed(message)) if message.contains("PLZL")),
            "{answer:?}"
        );
    }

    #[test]
    fn an_identical_repeated_row_is_one_fact() {
        let answer = parsed(&body(
            r#""tradedate","secid","before","after""#,
            r#"["2025-03-27","PLZL",1,10],["2025-03-27","PLZL",1,10]"#,
        ))
        .expect("the same fact twice is still one fact");
        assert_eq!(answer.len(), 1);
    }

    #[test]
    fn equivalent_rows_collapse_without_rewriting_the_evidence() {
        let rows = parsed(&body(
            r#""tradedate","secid","before","after""#,
            r#"["2025-03-27","PLZL",2,20],["2025-03-27","PLZL",1,10]"#,
        ))
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].before(), rows[0].after()), (1, 10));
        assert_eq!(rows[0].raw_row(), r#"["2025-03-27","PLZL",2,20]"#);
    }

    #[test]
    fn the_same_ratio_on_different_days_is_two_facts() {
        let answer = parsed(&body(
            r#""tradedate","secid","before","after""#,
            r#"["2025-03-27","PLZL",1,10],["2025-03-28","PLZL",1,10]"#,
        ))
        .expect("two dates");
        assert_eq!(answer.len(), 2);
    }

    #[test]
    fn an_added_column_does_not_shift_the_meanings() {
        let answer = parsed(&body(
            r#""tradedate","secid","before","after","newfield""#,
            r#"["2025-03-27","PLZL",1,10,"anything"]"#,
        ))
        .expect("an unknown column is not a reason to refuse the register");
        assert_eq!(answer.len(), 1);
        assert_eq!((answer[0].before(), answer[0].after()), (1, 10));
    }

    #[test]
    fn an_empty_register_is_a_valid_answer() {
        // No split has been published for this venue yet is different from
        // “the answer was not this register”.
        assert!(parsed(&body(r#""tradedate","secid","before","after""#, "")).is_ok());
    }

    #[test]
    fn a_body_without_the_register_block_is_refused() {
        for malformed in [
            "{}",
            r#"{"history":{"columns":[],"data":[]}}"#,
            r#"{"splits":null}"#,
            "not json",
        ] {
            assert!(
                matches!(parsed(malformed), Err(MarketError::Malformed(_))),
                "{malformed}"
            );
        }
    }

    #[test]
    fn a_row_that_is_not_an_array_is_refused() {
        assert!(matches!(
            parsed(&body(
                r#""tradedate","secid","before","after""#,
                r#"{"tradedate":"2025-03-27","secid":"PLZL","before":1,"after":10}"#,
            )),
            Err(MarketError::Malformed(_))
        ));
    }
}
