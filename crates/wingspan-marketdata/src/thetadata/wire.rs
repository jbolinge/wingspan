//! What the Theta Terminal sends, read leniently.
//!
//! Nothing here was observed on a live terminal: the shapes come from the
//! vendor's OpenAPI spec and its sample responses (checked in verbatim under
//! `tests/fixtures/thetadata/`). Where the spec's prose and its samples
//! disagree, the samples win — and where they leave room, the parser is
//! generous rather than strict, because a refused row is a hole in the book:
//!
//! * **Key order is arbitrary and unknown keys are ignored** — every row is a
//!   serde struct over named fields; serde ignores the rest.
//! * **Every number is "number or numeric string"**: the spec *types* several
//!   greeks fields as strings while every sample emits numbers. `null`,
//!   missing or unreadable → `None`, never a failed row.
//! * **Decimals go through the number's text**, never through arithmetic on
//!   an `f64`, so `1.47` is exactly `1.47`.
//! * **Timestamps carry 0–3 fractional digits and no zone**
//!   (`2025-08-20T15:25:31.03`, `2025-08-20T06:30:13`); the zone is
//!   America/New_York (implied by the vendor's own typed samples, RESEARCH
//!   §8.1) and [`ny_to_utc`] makes them instants.
//! * **An entry may come flattened** (the NDJSON shape, contract fields and
//!   data fields in one object): read as one contract with one data row.
//!
//! A row that cannot be read at all (not an object, no usable contract) is
//! skipped; the request core turns "rows were sent and none could be read"
//! into a `Decode` error.

use std::str::FromStr;

use chrono::{DateTime, LocalResult, NaiveDate, NaiveDateTime, TimeZone, Utc};
use chrono_tz::America::New_York;
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use wingspan_core::contract::Right;

use crate::source::DayRange;

/// Which contract one `{contract, data}` entry is about.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct ContractKey {
    #[serde(deserialize_with = "de_symbol")]
    pub symbol: String,
    #[serde(deserialize_with = "de_expiration")]
    pub expiration: NaiveDate,
    #[serde(deserialize_with = "de_strike")]
    pub strike: Decimal,
    #[serde(deserialize_with = "de_right")]
    pub right: Right,
}

/// One entry of an option snapshot / at-time / history answer.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ContractRows<T> {
    pub contract: ContractKey,
    pub data: Vec<T>,
}

/// NBBO (snapshot and at-time quote).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub(crate) struct QuoteRow {
    #[serde(deserialize_with = "de_ts")]
    pub timestamp: Option<NaiveDateTime>,
    #[serde(deserialize_with = "de_decimal")]
    pub bid: Option<Decimal>,
    #[serde(deserialize_with = "de_decimal")]
    pub ask: Option<Decimal>,
    #[serde(deserialize_with = "de_u64")]
    pub bid_size: Option<u64>,
    #[serde(deserialize_with = "de_u64")]
    pub ask_size: Option<u64>,
}

/// Day bar of an option or a stock (`close` = the day's last trade) or of an
/// index (its prints).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub(crate) struct OhlcRow {
    #[serde(deserialize_with = "de_ts")]
    pub timestamp: Option<NaiveDateTime>,
    #[serde(deserialize_with = "de_decimal")]
    pub open: Option<Decimal>,
    #[serde(deserialize_with = "de_decimal")]
    pub high: Option<Decimal>,
    #[serde(deserialize_with = "de_decimal")]
    pub low: Option<Decimal>,
    #[serde(deserialize_with = "de_decimal")]
    pub close: Option<Decimal>,
    #[serde(deserialize_with = "de_u64")]
    pub volume: Option<u64>,
}

impl OhlcRow {
    /// The bar as a day range, of the session its timestamp is in. A price of
    /// zero is no price; a row with none, or that does not say when it is
    /// from, is no range.
    pub(crate) fn day_range(&self) -> Option<DayRange> {
        let price = |v: Option<Decimal>| v.filter(|p| *p > Decimal::ZERO);
        let range = DayRange {
            open: price(self.open),
            high: price(self.high),
            low: price(self.low),
            session: self.timestamp?.date(),
        };
        (range.open.is_some() || range.high.is_some() || range.low.is_some()).then_some(range)
    }
}

/// Open interest as reported ~06:30 ET (the previous day's).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub(crate) struct OpenInterestRow {
    #[serde(deserialize_with = "de_ts")]
    pub timestamp: Option<NaiveDateTime>,
    #[serde(deserialize_with = "de_u64")]
    pub open_interest: Option<u64>,
}

/// Greeks (first order, or all — `gamma` is only on the `all` endpoints).
/// Units are Theta Data's: vega per 1.00 of vol.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub(crate) struct GreeksRow {
    #[serde(deserialize_with = "de_ts")]
    pub timestamp: Option<NaiveDateTime>,
    #[serde(deserialize_with = "de_f64")]
    pub delta: Option<f64>,
    #[serde(deserialize_with = "de_f64")]
    pub gamma: Option<f64>,
    #[serde(deserialize_with = "de_f64")]
    pub theta: Option<f64>,
    #[serde(deserialize_with = "de_f64")]
    pub vega: Option<f64>,
    #[serde(deserialize_with = "de_f64")]
    pub implied_vol: Option<f64>,
    #[serde(deserialize_with = "de_f64")]
    pub iv_error: Option<f64>,
    #[serde(deserialize_with = "de_f64")]
    pub underlying_price: Option<f64>,
}

/// Index level (snapshot and at-time).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub(crate) struct PriceRow {
    #[serde(deserialize_with = "de_ts")]
    pub timestamp: Option<NaiveDateTime>,
    #[serde(deserialize_with = "de_decimal")]
    pub price: Option<Decimal>,
}

/// Index end-of-day report. It has no date column: the trading date is the
/// date part of `last_trade` (or `created`).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub(crate) struct EodRow {
    #[serde(deserialize_with = "de_decimal")]
    pub close: Option<Decimal>,
    #[serde(deserialize_with = "de_ts")]
    pub last_trade: Option<NaiveDateTime>,
    #[serde(deserialize_with = "de_ts")]
    pub created: Option<NaiveDateTime>,
}

impl EodRow {
    /// The trading date the report is about, when it says.
    pub(crate) fn date(&self) -> Option<NaiveDate> {
        self.last_trade.or(self.created).map(|t| t.date())
    }
}

/// `/option/list/expirations`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct ExpirationRow {
    #[serde(default, deserialize_with = "de_symbol")]
    pub symbol: String,
    #[serde(deserialize_with = "de_expiration")]
    pub expiration: NaiveDate,
}

/// `/option/list/contracts/*` — flat contract rows.
#[allow(dead_code)] // the history half's
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct ListContractRow {
    #[serde(deserialize_with = "de_symbol")]
    pub symbol: String,
    #[serde(deserialize_with = "de_expiration")]
    pub expiration: NaiveDate,
    #[serde(deserialize_with = "de_strike")]
    pub strike: Decimal,
    #[serde(deserialize_with = "de_right")]
    pub right: Right,
}

// ------------------------------------------------------------ envelopes

/// The `response` array of a JSON body, or `None` when the body is not JSON
/// or carries no such array.
pub(crate) fn response_array(body: &str) -> Option<Vec<Value>> {
    match serde_json::from_str::<Value>(body).ok()? {
        Value::Object(mut map) => match map.remove("response")? {
            Value::Array(rows) => Some(rows),
            _ => None,
        },
        _ => None,
    }
}

/// Every readable flat row of `rows`; unreadable ones are skipped.
pub(crate) fn flat_rows<T: DeserializeOwned>(rows: &[Value]) -> Vec<T> {
    rows.iter()
        .filter_map(|row| serde_json::from_value(row.clone()).ok())
        .collect()
}

/// Every readable `{contract, data}` entry of `rows`. An entry whose contract
/// cannot be read is skipped; inside a readable entry, unreadable data rows
/// are skipped. A flattened entry (contract fields beside the data fields,
/// the NDJSON shape) is read as one data row.
pub(crate) fn contract_rows<T: DeserializeOwned>(rows: &[Value]) -> Vec<ContractRows<T>> {
    rows.iter().filter_map(contract_entry).collect()
}

fn contract_entry<T: DeserializeOwned>(entry: &Value) -> Option<ContractRows<T>> {
    let object = entry.as_object()?;
    if let Some(contract) = object.get("contract") {
        let contract: ContractKey = serde_json::from_value(contract.clone()).ok()?;
        let data = match object.get("data") {
            Some(Value::Array(data)) => flat_rows(data),
            Some(row @ Value::Object(_)) => flat_rows(std::slice::from_ref(row)),
            _ => Vec::new(),
        };
        Some(ContractRows { contract, data })
    } else {
        // The NDJSON shape: the contract's keys flattened into the row.
        let contract: ContractKey = serde_json::from_value(entry.clone()).ok()?;
        let data = flat_rows(std::slice::from_ref(entry));
        Some(ContractRows { contract, data })
    }
}

// ---------------------------------------------------------- timestamps

/// `"YYYY-MM-DDTHH:MM:SS"` with 0–3 (up to 9 accepted) fractional digits and
/// no zone. A space instead of the `T` is accepted too. Anything else → `None`.
pub(crate) fn parse_ts(raw: &str) -> Option<NaiveDateTime> {
    let raw = raw.trim();
    let (date, time) = raw.split_once(['T', ' '])?;
    let date = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let (hms, fraction) = match time.split_once('.') {
        Some((hms, fraction)) => (hms, Some(fraction)),
        None => (time, None),
    };
    let hms = chrono::NaiveTime::parse_from_str(hms, "%H:%M:%S").ok()?;
    let nanos = match fraction {
        None => 0,
        Some(f) if !f.is_empty() && f.len() <= 9 && f.bytes().all(|b| b.is_ascii_digit()) => {
            let padded = format!("{f:0<9}");
            padded.parse::<u32>().ok()?
        }
        Some(_) => return None,
    };
    let time = hms + chrono::Duration::nanoseconds(i64::from(nanos));
    Some(date.and_time(time))
}

/// America/New_York wall time → UTC. Ambiguous (the fall-back hour) → the
/// earlier instant; nonexistent (the spring-forward gap) → the naive time
/// one hour later.
pub(crate) fn ny_to_utc(naive: NaiveDateTime) -> DateTime<Utc> {
    match New_York.from_local_datetime(&naive) {
        LocalResult::Single(t) => t.with_timezone(&Utc),
        LocalResult::Ambiguous(earlier, later) => earlier.min(later).with_timezone(&Utc),
        LocalResult::None => match New_York
            .from_local_datetime(&(naive + chrono::Duration::hours(1)))
        {
            LocalResult::Single(t) => t.with_timezone(&Utc),
            LocalResult::Ambiguous(earlier, _) => earlier.with_timezone(&Utc),
            // Unreachable for America/New_York; treat the wall time as EST.
            LocalResult::None => {
                DateTime::<Utc>::from_naive_utc_and_offset(naive + chrono::Duration::hours(5), Utc)
            }
        },
    }
}

/// UTC → America/New_York wall time (the fake terminal's timestamps, and
/// `history.rs`'s `time_of_day`; unused in a build without either).
#[cfg_attr(not(feature = "testing"), allow(dead_code))]
pub(crate) fn utc_to_ny(at: DateTime<Utc>) -> NaiveDateTime {
    at.with_timezone(&New_York).naive_local()
}

// ------------------------------------------------- lenient deserializers

fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => Some(s.trim().to_string()),
        _ => None,
    }
}

/// A number or numeric string as an `f64` (non-finite values are kept; the
/// callers that care drop them).
pub(crate) fn lenient_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// A number or numeric string as an exact `Decimal`, through its text.
pub(crate) fn lenient_decimal(value: &Value) -> Option<Decimal> {
    let text = text_of(value)?;
    Decimal::from_str(&text)
        .or_else(|_| Decimal::from_scientific(&text))
        .ok()
        .map(|d| d.normalize())
}

fn lenient_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(n) => n.as_u64().or_else(|| {
            n.as_f64()
                .filter(|f| f.is_finite() && *f >= 0.0 && f.fract() == 0.0)
                .map(|f| f as u64)
        }),
        Value::String(s) => {
            let s = s.trim();
            s.parse::<u64>().ok().or_else(|| {
                s.parse::<f64>()
                    .ok()
                    .filter(|f| f.is_finite() && *f >= 0.0 && f.fract() == 0.0)
                    .map(|f| f as u64)
            })
        }
        _ => None,
    }
}

fn lenient_date(value: &Value) -> Option<NaiveDate> {
    let text = text_of(value)?;
    NaiveDate::parse_from_str(&text, "%Y-%m-%d")
        .or_else(|_| NaiveDate::parse_from_str(&text, "%Y%m%d"))
        .ok()
}

fn optional<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Option::<Value>::deserialize(d)
}

fn de_f64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    Ok(optional(d)?.as_ref().and_then(lenient_f64))
}

fn de_decimal<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Decimal>, D::Error> {
    Ok(optional(d)?.as_ref().and_then(lenient_decimal))
}

fn de_u64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    Ok(optional(d)?.as_ref().and_then(lenient_u64))
}

fn de_ts<'de, D: Deserializer<'de>>(d: D) -> Result<Option<NaiveDateTime>, D::Error> {
    Ok(optional(d)?
        .as_ref()
        .and_then(Value::as_str)
        .and_then(parse_ts))
}

fn de_symbol<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    optional(d)?
        .as_ref()
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_uppercase())
        .ok_or_else(|| serde::de::Error::custom("symbol is not a string"))
}

fn de_expiration<'de, D: Deserializer<'de>>(d: D) -> Result<NaiveDate, D::Error> {
    optional(d)?
        .as_ref()
        .and_then(lenient_date)
        .ok_or_else(|| serde::de::Error::custom("unreadable expiration"))
}

fn de_strike<'de, D: Deserializer<'de>>(d: D) -> Result<Decimal, D::Error> {
    optional(d)?
        .as_ref()
        .and_then(lenient_decimal)
        .filter(|k| *k > Decimal::ZERO)
        .ok_or_else(|| serde::de::Error::custom("unreadable strike"))
}

fn de_right<'de, D: Deserializer<'de>>(d: D) -> Result<Right, D::Error> {
    optional(d)?
        .as_ref()
        .and_then(Value::as_str)
        .and_then(|s| match s.trim().to_ascii_uppercase().as_str() {
            "CALL" | "C" => Some(Right::Call),
            "PUT" | "P" => Some(Right::Put),
            _ => None,
        })
        .ok_or_else(|| serde::de::Error::custom("unreadable right"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{NaiveTime, Timelike};
    use rust_decimal_macros::dec;

    macro_rules! fixture {
        ($name:literal) => {
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/thetadata/",
                $name
            ))
        };
    }

    fn ts(raw: &str) -> NaiveDateTime {
        parse_ts(raw).unwrap_or_else(|| panic!("{raw} should parse"))
    }

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn the_vendor_snapshot_quote_sample_reads_exactly() {
        let rows = response_array(fixture!("snapshot_quote.json")).unwrap();
        let entries = contract_rows::<QuoteRow>(&rows);
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(
            entry.contract,
            ContractKey {
                symbol: "AAPL".into(),
                expiration: day(2026, 1, 16),
                strike: dec!(275),
                right: Right::Call,
            }
        );
        assert_eq!(
            entry.data,
            vec![QuoteRow {
                timestamp: Some(ts("2025-08-20T15:59:59.805")),
                bid: Some(dec!(1.47)),
                ask: Some(dec!(1.50)),
                bid_size: Some(5),
                ask_size: Some(25),
            }]
        );
        // Exact decimals, not an f64 round trip.
        assert_eq!(entry.data[0].bid.unwrap().to_string(), "1.47");
        assert_eq!(entry.data[0].ask.unwrap().to_string(), "1.5");
    }

    #[test]
    fn the_vendor_greeks_samples_read_in_theta_datas_units() {
        let rows = response_array(fixture!("snapshot_greeks_first_order.json")).unwrap();
        let entries = contract_rows::<GreeksRow>(&rows);
        let row = &entries[0].data[0];
        assert_eq!(row.delta, Some(0.1060));
        assert_eq!(row.theta, Some(-0.0217));
        assert_eq!(row.vega, Some(26.3226), "vega per 1.00 vol on the wire");
        assert_eq!(row.implied_vol, Some(0.2142));
        assert_eq!(row.iv_error, Some(-0.0003));
        assert_eq!(row.underlying_price, Some(225.74));
        assert_eq!(row.gamma, None, "first order carries no gamma");
        assert_eq!(row.timestamp, Some(ts("2025-08-20T15:59:59.805")));

        let rows = response_array(fixture!("snapshot_greeks_all.json")).unwrap();
        let entries = contract_rows::<GreeksRow>(&rows);
        assert_eq!(entries[0].contract.strike, dec!(170));
        assert_eq!(entries[0].contract.expiration, day(2026, 5, 15));
        let row = &entries[0].data[0];
        assert_eq!(row.gamma, Some(0.0027));
        assert_eq!(row.delta, Some(0.9085));
        assert_eq!(row.vega, Some(31.7235));
        assert_eq!(row.iv_error, Some(0.0));
        assert_eq!(row.timestamp, Some(ts("2025-08-20T15:59:59.677")));
    }

    #[test]
    fn the_vendor_ohlc_and_open_interest_samples_read() {
        let rows = response_array(fixture!("snapshot_ohlc.json")).unwrap();
        let entries = contract_rows::<OhlcRow>(&rows);
        assert_eq!(
            entries[0].data,
            vec![OhlcRow {
                // Two fractional digits.
                timestamp: Some(ts("2025-08-20T15:25:31.03")),
                open: Some(dec!(1.78)),
                high: Some(dec!(1.78)),
                low: Some(dec!(1.51)),
                close: Some(dec!(1.51)),
                volume: Some(202),
            }]
        );
        assert_eq!(
            entries[0].data[0].timestamp.unwrap().nanosecond(),
            30_000_000
        );

        let rows = response_array(fixture!("snapshot_open_interest.json")).unwrap();
        let entries = contract_rows::<OpenInterestRow>(&rows);
        assert_eq!(
            entries[0].data,
            vec![OpenInterestRow {
                // No fractional digits at all.
                timestamp: Some(ts("2025-08-20T06:30:13")),
                open_interest: Some(8066),
            }]
        );
    }

    #[test]
    fn the_vendor_index_samples_read() {
        let rows = response_array(fixture!("index_snapshot_price.json")).unwrap();
        let prices = flat_rows::<PriceRow>(&rows);
        assert_eq!(
            prices,
            vec![PriceRow {
                timestamp: Some(ts("2025-08-20T16:02:06")),
                price: Some(dec!(6395.78)),
            }]
        );

        let rows = response_array(fixture!("index_snapshot_ohlc.json")).unwrap();
        let bars = flat_rows::<OhlcRow>(&rows);
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].close, Some(dec!(6395.78)));
        assert_eq!(
            bars[0].day_range(),
            Some(DayRange {
                open: Some(dec!(6406.62)),
                high: Some(dec!(6408.40)),
                low: Some(dec!(6343.86)),
                session: day(2025, 8, 20),
            })
        );

        let rows = response_array(fixture!("index_at_time_price.json")).unwrap();
        let prices = flat_rows::<PriceRow>(&rows);
        assert_eq!(prices.len(), 5);
        assert_eq!(prices[0].price, Some(dec!(5725.15)));
        assert_eq!(prices[4].timestamp, Some(ts("2024-11-08T09:30:01")));

        let rows = response_array(fixture!("index_history_eod.json")).unwrap();
        let eod = flat_rows::<EodRow>(&rows);
        assert_eq!(eod.len(), 5);
        assert_eq!(eod[0].close, Some(dec!(5712.69)));
        assert_eq!(eod[0].date(), Some(day(2024, 11, 4)));
        assert_eq!(eod[0].created, Some(ts("2024-11-04T17:19:50.198")));
        assert_eq!(eod[4].date(), Some(day(2024, 11, 8)));
    }

    #[test]
    fn a_bar_without_a_price_or_a_time_is_no_day_range() {
        let bar = OhlcRow {
            timestamp: Some(ts("2026-09-01T09:31:00")),
            open: Some(dec!(0)),
            high: Some(dec!(12)),
            ..OhlcRow::default()
        };
        let range = bar.day_range().unwrap();
        assert_eq!(
            (range.open, range.high, range.low),
            (None, Some(dec!(12)), None)
        );
        let zero = OhlcRow {
            high: Some(dec!(0)),
            ..bar.clone()
        };
        assert_eq!(zero.day_range(), None);
        let undated = OhlcRow {
            timestamp: None,
            ..bar
        };
        assert_eq!(undated.day_range(), None);
    }

    #[test]
    fn the_vendor_list_samples_read() {
        let rows = response_array(fixture!("list_expirations.json")).unwrap();
        let list = flat_rows::<ExpirationRow>(&rows);
        assert_eq!(list.len(), 5);
        assert_eq!(
            list[0],
            ExpirationRow {
                symbol: "AAPL".into(),
                expiration: day(2012, 6, 1)
            }
        );

        let rows = response_array(fixture!("list_contracts.json")).unwrap();
        let list = flat_rows::<ListContractRow>(&rows);
        assert_eq!(list.len(), 5);
        assert_eq!(
            list[2],
            ListContractRow {
                symbol: "AAL".into(),
                expiration: day(2022, 9, 30),
                strike: dec!(14.5),
                right: Right::Call,
            }
        );
        assert_eq!(list[3].right, Right::Put);
    }

    #[test]
    fn the_vendor_history_samples_read() {
        let rows = response_array(fixture!("at_time_quote.json")).unwrap();
        let entries = contract_rows::<QuoteRow>(&rows);
        assert_eq!(entries[0].data[0].bid, Some(dec!(3.95)));
        assert_eq!(
            entries[0].data[0].timestamp,
            Some(ts("2024-11-04T09:30:00.91"))
        );

        let rows = response_array(fixture!("greeks_history_first_order.json")).unwrap();
        let entries = contract_rows::<GreeksRow>(&rows);
        assert_eq!(entries[0].data.len(), 5);
        // A failed solve is a 200 row: iv_error 100, implied_vol 0.25.
        assert_eq!(entries[0].data[0].iv_error, Some(100.0));
        assert_eq!(entries[0].data[0].implied_vol, Some(0.25));
        assert_eq!(entries[0].contract.strike, dec!(262.5));
    }

    #[test]
    fn shuffled_keys_strings_unknown_keys_and_flattened_entries_all_read() {
        let rows = response_array(fixture!("quote_lenient.json")).unwrap();
        assert_eq!(rows.len(), 7);
        let entries = contract_rows::<QuoteRow>(&rows);
        // The bad strike, the bad right and the bare number are skipped.
        assert_eq!(entries.len(), 4);

        let first = &entries[0];
        assert_eq!(first.contract.symbol, "SPXW");
        assert_eq!(first.contract.expiration, day(2026, 9, 18));
        assert_eq!(first.contract.strike, dec!(6400));
        assert_eq!(first.contract.right, Right::Put);
        assert_eq!(first.data[0].bid, Some(dec!(12.30)));
        assert_eq!(first.data[0].bid_size, Some(7));
        assert_eq!(first.data[0].ask_size, Some(9));

        let second = &entries[1];
        assert_eq!(second.contract.expiration, day(2026, 9, 18), "a number");
        assert_eq!(second.contract.strike, dec!(6425.5));
        assert_eq!(second.contract.right, Right::Call);
        assert_eq!(second.data.len(), 2);
        assert_eq!(
            second.data[0].timestamp,
            Some(ts("2026-09-01T10:15:00.100"))
        );
        assert_eq!(second.data[1].ask_size, None, "null is absent");

        assert_eq!(entries[2].data[0].bid, Some(Decimal::ZERO));

        let flat = &entries[3];
        assert_eq!(flat.contract.strike, dec!(6500));
        assert_eq!(flat.contract.right, Right::Put);
        assert_eq!(flat.data.len(), 1);
        assert_eq!(flat.data[0].ask, Some(dec!(21.0)));
    }

    #[test]
    fn an_empty_response_is_an_empty_list_and_other_bodies_are_not_json() {
        assert_eq!(response_array(fixture!("empty.json")), Some(Vec::new()));
        assert_eq!(response_array(fixture!("snapshot_quote.csv")), None);
        assert_eq!(response_array(fixture!("not_json.html")), None);
        assert_eq!(response_array("{\"header\":{}}"), None);
        assert_eq!(response_array("{\"response\":{}}"), None);
        assert_eq!(response_array("[]"), None);
        assert_eq!(response_array(""), None);
    }

    #[test]
    fn timestamps_take_zero_to_three_fractional_digits() {
        let base = day(2025, 8, 20).and_hms_opt(15, 25, 31).unwrap();
        assert_eq!(parse_ts("2025-08-20T15:25:31"), Some(base));
        assert_eq!(parse_ts("2025-08-20T15:25:31.0"), Some(base), "one digit");
        assert_eq!(
            parse_ts("2025-08-20T15:25:31.03").unwrap().nanosecond(),
            30_000_000
        );
        assert_eq!(
            parse_ts("2025-08-20T15:25:31.805").unwrap().nanosecond(),
            805_000_000
        );
        assert_eq!(
            parse_ts("2025-08-20T15:25:31.123456789")
                .unwrap()
                .nanosecond(),
            123_456_789
        );
        assert_eq!(parse_ts(" 2025-08-20 15:25:31 "), Some(base));
        for bad in [
            "",
            "2025-08-20",
            "2025-08-20T",
            "2025-08-20T15:25",
            "2025-08-20T15:25:31.",
            "2025-08-20T15:25:31.1234567890",
            "2025-08-20T15:25:31.x",
            "2025-08-20T15:25:31Z",
            "20250820T152531",
            "yesterday",
        ] {
            assert_eq!(parse_ts(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn new_york_times_become_utc_on_both_sides_of_both_dst_changes() {
        let ny = |s: &str| ny_to_utc(ts(s)).to_rfc3339();
        // Summer: EDT, UTC-4.
        assert_eq!(ny("2025-08-20T16:02:06"), "2025-08-20T20:02:06+00:00");
        // Winter: EST, UTC-5.
        assert_eq!(ny("2024-11-04T09:30:01"), "2024-11-04T14:30:01+00:00");
        // Spring forward, 2026-03-08: 01:59 EST, then 03:00 EDT.
        assert_eq!(ny("2026-03-08T01:59:00"), "2026-03-08T06:59:00+00:00");
        assert_eq!(ny("2026-03-08T03:00:00"), "2026-03-08T07:00:00+00:00");
        // The nonexistent 02:30 is read an hour later.
        assert_eq!(ny("2026-03-08T02:30:00"), "2026-03-08T07:30:00+00:00");
        // The Friday before and the Monday after, for the session times.
        assert_eq!(ny("2026-03-06T09:30:00"), "2026-03-06T14:30:00+00:00");
        assert_eq!(ny("2026-03-09T09:30:00"), "2026-03-09T13:30:00+00:00");
        // Fall back, 2026-11-01: 01:30 happens twice; the earlier (EDT) wins.
        assert_eq!(ny("2026-11-01T01:30:00"), "2026-11-01T05:30:00+00:00");
        assert_eq!(ny("2026-11-01T00:59:00"), "2026-11-01T04:59:00+00:00");
        assert_eq!(ny("2026-11-01T02:00:00"), "2026-11-01T07:00:00+00:00");
        assert_eq!(ny("2026-10-30T16:00:00"), "2026-10-30T20:00:00+00:00");
        assert_eq!(ny("2026-11-02T16:00:00"), "2026-11-02T21:00:00+00:00");
        // Milliseconds survive the conversion.
        assert_eq!(
            ny_to_utc(ts("2025-08-20T15:59:59.805")).timestamp_subsec_millis(),
            805
        );
    }

    #[test]
    fn utc_to_new_york_is_the_inverse_off_the_gaps() {
        for raw in [
            "2026-03-06T09:30:00",
            "2026-03-09T09:30:00",
            "2026-10-30T16:00:00",
            "2026-11-02T16:00:00.250",
        ] {
            let naive = ts(raw);
            assert_eq!(utc_to_ny(ny_to_utc(naive)), naive, "{raw}");
        }
        let at = ny_to_utc(ts("2026-08-31T12:00:00"));
        assert_eq!(
            utc_to_ny(at).time(),
            NaiveTime::from_hms_opt(12, 0, 0).unwrap()
        );
    }

    #[test]
    fn numbers_arrive_as_numbers_or_strings() {
        let v = |s: &str| serde_json::from_str::<Value>(s).unwrap();
        assert_eq!(lenient_f64(&v("0.1060")), Some(0.106));
        assert_eq!(lenient_f64(&v("\"-0.0217\"")), Some(-0.0217));
        assert_eq!(lenient_f64(&v("\" 26.3226 \"")), Some(26.3226));
        assert_eq!(lenient_f64(&v("null")), None);
        assert_eq!(lenient_f64(&v("\"n/a\"")), None);
        assert_eq!(lenient_f64(&v("true")), None);
        assert_eq!(lenient_decimal(&v("275.000")), Some(dec!(275)));
        assert_eq!(lenient_decimal(&v("\"6402.50\"")), Some(dec!(6402.5)));
        assert_eq!(lenient_decimal(&v("\"1e2\"")), Some(dec!(100)));
        assert_eq!(lenient_decimal(&v("0.1")), Some(dec!(0.1)));
        assert_eq!(lenient_u64(&v("8066")), Some(8066));
        assert_eq!(lenient_u64(&v("\"8066\"")), Some(8066));
        assert_eq!(lenient_u64(&v("9.0")), Some(9));
        assert_eq!(lenient_u64(&v("9.5")), None);
        assert_eq!(lenient_u64(&v("-1")), None);

        // A greeks row whose every number is a string.
        let row: GreeksRow = serde_json::from_value(v(
            r#"{"theta":"-0.0217","delta":"0.1060","vega":"26.3226","implied_vol":"0.2142",
                "iv_error":"-0.0003","gamma":"0.0027","timestamp":"2025-08-20T15:59:59.805",
                "underlying_price":"225.74","epsilon":"x"}"#,
        ))
        .unwrap();
        assert_eq!(row.delta, Some(0.106));
        assert_eq!(row.gamma, Some(0.0027));
        assert_eq!(row.vega, Some(26.3226));
        assert_eq!(row.iv_error, Some(-0.0003));
        // A row with garbage in every field still reads, as all-None.
        let row: QuoteRow =
            serde_json::from_value(v(r#"{"bid":"x","ask":[],"timestamp":5}"#)).unwrap();
        assert_eq!(row, QuoteRow::default());
    }
}
