//! The closed set of read paths the client may request, and their queries.
//!
//! **`GET /v3/terminal/shutdown` kills the Theta Terminal.** Nothing in this
//! module can produce it: every URL the client sends is
//! `format!("{base_url}{}?{query}", endpoint.path())` for one of the
//! [`Endpoint`] variants below, there is no variant for the shutdown (or the
//! streaming `fpss`, or any `/v2`) path, and no function anywhere in the
//! client takes a path string. A test asserts both halves.

use chrono::{NaiveDate, NaiveTime};
use rust_decimal::Decimal;
use serde::Serialize;
use wingspan_core::contract::Right;

use crate::http::percent_encode;

/// One read path of the Theta Terminal v3 API that Wingspan uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Endpoint {
    /// `/terminal/mdds/status` (text/plain, no `format` parameter).
    MddsStatus,
    /// `/index/snapshot/price`
    IndexSnapshotPrice,
    /// `/index/snapshot/ohlc`
    IndexSnapshotOhlc,
    /// `/index/history/eod`
    IndexHistoryEod,
    /// `/index/at_time/price`
    IndexAtTimePrice,
    /// `/stock/snapshot/quote`
    StockSnapshotQuote,
    /// `/stock/snapshot/ohlc`
    StockSnapshotOhlc,
    /// `/stock/history/eod`
    StockHistoryEod,
    /// `/stock/at_time/quote`
    StockAtTimeQuote,
    /// `/option/list/expirations`
    OptionListExpirations,
    /// `/option/list/contracts/quote`
    OptionListContractsQuote,
    /// `/option/snapshot/quote`
    OptionSnapshotQuote,
    /// `/option/snapshot/ohlc`
    OptionSnapshotOhlc,
    /// `/option/snapshot/open_interest`
    OptionSnapshotOpenInterest,
    /// `/option/snapshot/greeks/first_order`
    OptionSnapshotGreeksFirstOrder,
    /// `/option/snapshot/greeks/all`
    OptionSnapshotGreeksAll,
    /// `/option/at_time/quote`
    OptionAtTimeQuote,
    /// `/option/history/greeks/first_order`
    OptionHistoryGreeksFirstOrder,
    /// `/option/history/greeks/all`
    OptionHistoryGreeksAll,
}

impl Endpoint {
    /// Every endpoint, in declaration order.
    pub const ALL: [Endpoint; 19] = [
        Endpoint::MddsStatus,
        Endpoint::IndexSnapshotPrice,
        Endpoint::IndexSnapshotOhlc,
        Endpoint::IndexHistoryEod,
        Endpoint::IndexAtTimePrice,
        Endpoint::StockSnapshotQuote,
        Endpoint::StockSnapshotOhlc,
        Endpoint::StockHistoryEod,
        Endpoint::StockAtTimeQuote,
        Endpoint::OptionListExpirations,
        Endpoint::OptionListContractsQuote,
        Endpoint::OptionSnapshotQuote,
        Endpoint::OptionSnapshotOhlc,
        Endpoint::OptionSnapshotOpenInterest,
        Endpoint::OptionSnapshotGreeksFirstOrder,
        Endpoint::OptionSnapshotGreeksAll,
        Endpoint::OptionAtTimeQuote,
        Endpoint::OptionHistoryGreeksFirstOrder,
        Endpoint::OptionHistoryGreeksAll,
    ];

    /// Relative to the base URL (which ends in `/v3`), e.g.
    /// `"/option/snapshot/quote"`.
    #[must_use]
    pub const fn path(self) -> &'static str {
        match self {
            Endpoint::MddsStatus => "/terminal/mdds/status",
            Endpoint::IndexSnapshotPrice => "/index/snapshot/price",
            Endpoint::IndexSnapshotOhlc => "/index/snapshot/ohlc",
            Endpoint::IndexHistoryEod => "/index/history/eod",
            Endpoint::IndexAtTimePrice => "/index/at_time/price",
            Endpoint::StockSnapshotQuote => "/stock/snapshot/quote",
            Endpoint::StockSnapshotOhlc => "/stock/snapshot/ohlc",
            Endpoint::StockHistoryEod => "/stock/history/eod",
            Endpoint::StockAtTimeQuote => "/stock/at_time/quote",
            Endpoint::OptionListExpirations => "/option/list/expirations",
            Endpoint::OptionListContractsQuote => "/option/list/contracts/quote",
            Endpoint::OptionSnapshotQuote => "/option/snapshot/quote",
            Endpoint::OptionSnapshotOhlc => "/option/snapshot/ohlc",
            Endpoint::OptionSnapshotOpenInterest => "/option/snapshot/open_interest",
            Endpoint::OptionSnapshotGreeksFirstOrder => "/option/snapshot/greeks/first_order",
            Endpoint::OptionSnapshotGreeksAll => "/option/snapshot/greeks/all",
            Endpoint::OptionAtTimeQuote => "/option/at_time/quote",
            Endpoint::OptionHistoryGreeksFirstOrder => "/option/history/greeks/first_order",
            Endpoint::OptionHistoryGreeksAll => "/option/history/greeks/all",
        }
    }

    /// Inverse of [`Endpoint::path`] (the fake terminal dispatches on it).
    /// `None` for anything else — `/terminal/shutdown` included.
    #[must_use]
    pub fn from_path(path: &str) -> Option<Endpoint> {
        Endpoint::ALL.into_iter().find(|e| e.path() == path)
    }

    /// Human name used in sentences and in `thetadata-check`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Endpoint::MddsStatus => "terminal status",
            Endpoint::IndexSnapshotPrice => "index snapshot price",
            Endpoint::IndexSnapshotOhlc => "index snapshot day range",
            Endpoint::IndexHistoryEod => "index end-of-day",
            Endpoint::IndexAtTimePrice => "index price at a time",
            Endpoint::StockSnapshotQuote => "stock snapshot quote",
            Endpoint::StockSnapshotOhlc => "stock snapshot price",
            Endpoint::StockHistoryEod => "stock end-of-day",
            Endpoint::StockAtTimeQuote => "stock quote at a time",
            Endpoint::OptionListExpirations => "option expiration list",
            Endpoint::OptionListContractsQuote => "option contract list",
            Endpoint::OptionSnapshotQuote => "option snapshot quote",
            Endpoint::OptionSnapshotOhlc => "option snapshot volume",
            Endpoint::OptionSnapshotOpenInterest => "option snapshot open interest",
            Endpoint::OptionSnapshotGreeksFirstOrder => "option snapshot greeks (first order)",
            Endpoint::OptionSnapshotGreeksAll => "option snapshot greeks (all)",
            Endpoint::OptionAtTimeQuote => "option quote at a time",
            Endpoint::OptionHistoryGreeksFirstOrder => "option historical greeks (first order)",
            Endpoint::OptionHistoryGreeksAll => "option historical greeks (all)",
        }
    }

    /// Whether the endpoint reads the archive rather than the latest
    /// message: those get the long timeout.
    #[must_use]
    pub const fn is_history(self) -> bool {
        matches!(
            self,
            Endpoint::IndexAtTimePrice
                | Endpoint::StockHistoryEod
                | Endpoint::StockAtTimeQuote
                | Endpoint::OptionAtTimeQuote
                | Endpoint::OptionHistoryGreeksFirstOrder
                | Endpoint::OptionHistoryGreeksAll
                | Endpoint::OptionListContractsQuote
        )
    }

    /// Whether a JSON answer is a list of `{contract, data}` entries rather
    /// than flat rows.
    #[must_use]
    pub const fn is_per_contract(self) -> bool {
        matches!(
            self,
            Endpoint::OptionSnapshotQuote
                | Endpoint::OptionSnapshotOhlc
                | Endpoint::OptionSnapshotOpenInterest
                | Endpoint::OptionSnapshotGreeksFirstOrder
                | Endpoint::OptionSnapshotGreeksAll
                | Endpoint::OptionAtTimeQuote
                | Endpoint::OptionHistoryGreeksFirstOrder
                | Endpoint::OptionHistoryGreeksAll
        )
    }

    /// What a 471 on this endpoint means the subscription lacks.
    #[must_use]
    pub const fn subscription_need(self) -> &'static str {
        match self {
            Endpoint::MddsStatus => "the terminal status",
            Endpoint::IndexSnapshotPrice | Endpoint::IndexSnapshotOhlc => {
                "real-time index data (Indices Standard or Pro)"
            }
            Endpoint::IndexHistoryEod => "index end-of-day data",
            Endpoint::IndexAtTimePrice => "historical index data (Indices Value or better)",
            Endpoint::StockSnapshotQuote => "stock quotes (Stocks Value or better)",
            Endpoint::StockSnapshotOhlc => "stock prices (Stocks Value or better)",
            Endpoint::StockHistoryEod => "stock end-of-day data",
            Endpoint::StockAtTimeQuote => "historical stock quotes (Stocks Value or better)",
            Endpoint::OptionListExpirations => "the option expiration list",
            Endpoint::OptionListContractsQuote => {
                "the historical option contract list (Options Value or better)"
            }
            Endpoint::OptionSnapshotQuote => "option quotes (Options Value or better)",
            Endpoint::OptionSnapshotOhlc => "option volume (Options Value or better)",
            Endpoint::OptionSnapshotOpenInterest => "open interest (Options Value or better)",
            Endpoint::OptionSnapshotGreeksFirstOrder => "option greeks (Options Standard or Pro)",
            Endpoint::OptionSnapshotGreeksAll => {
                "gamma and the other second-order greeks (Options Pro)"
            }
            Endpoint::OptionAtTimeQuote => "historical option quotes (Options Value or better)",
            Endpoint::OptionHistoryGreeksFirstOrder => {
                "historical option greeks (Options Standard or Pro)"
            }
            Endpoint::OptionHistoryGreeksAll => "historical gamma (Options Pro)",
        }
    }
}

/// Ordered query parameters.
///
/// Values are percent-encoded with [`percent_encode`] EXCEPT the comma in a
/// symbol list (`symbol=SPX,SPXW`) and the colons of a time
/// (`time_of_day=09:30:00.000`), which are sent literally exactly as the
/// vendor's own sample URLs spell them (both are legal in a query). `format=json`
/// is appended LAST by the request core for every endpoint except
/// [`Endpoint::MddsStatus`] — never by callers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Query(Vec<(&'static str, String)>);

impl Query {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn push(mut self, key: &'static str, encoded: String) -> Self {
        self.0.push((key, encoded));
        self
    }

    /// `symbol=SPXW`
    pub(crate) fn symbol(self, symbol: &str) -> Self {
        self.push("symbol", percent_encode(symbol))
    }

    /// `symbol=SPX,SPXW` — the comma is literal.
    #[allow(dead_code)] // the history half's (the dated contract list)
    pub(crate) fn symbols(self, symbols: &[&str]) -> Self {
        let joined = symbols
            .iter()
            .map(|s| percent_encode(s))
            .collect::<Vec<_>>()
            .join(",");
        self.push("symbol", joined)
    }

    /// `expiration=20260918`
    pub(crate) fn expiration(self, expiry: NaiveDate) -> Self {
        self.date("expiration", expiry)
    }

    /// `{key}=YYYYMMDD`
    pub(crate) fn date(self, key: &'static str, date: NaiveDate) -> Self {
        self.push(key, date.format("%Y%m%d").to_string())
    }

    /// `{key}=HH:MM:SS.SSS` (New York wall time), colons literal.
    pub(crate) fn time(self, key: &'static str, time: NaiveTime) -> Self {
        self.push(key, time.format("%H:%M:%S%.3f").to_string())
    }

    /// `strike=6400.000` — dollars, three decimals.
    pub(crate) fn strike(self, strike: Decimal) -> Self {
        self.push("strike", percent_encode(&format!("{strike:.3}")))
    }

    /// `right=call` | `right=put`
    pub(crate) fn right(self, right: Right) -> Self {
        self.push(
            "right",
            match right {
                Right::Call => "call",
                Right::Put => "put",
            }
            .to_string(),
        )
    }

    /// Any other parameter (`interval=1m`).
    pub(crate) fn param(self, key: &'static str, value: impl Into<String>) -> Self {
        self.push(key, percent_encode(&value.into()))
    }

    /// The encoded query, without `format=json`.
    pub(crate) fn encode(&self) -> String {
        self.0
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn the_closed_set_cannot_reach_the_shutdown_path() {
        for endpoint in Endpoint::ALL {
            let path = endpoint.path();
            assert!(!path.contains("shutdown"), "{path}");
            assert!(!path.contains("fpss"), "{path}");
            assert!(!path.starts_with("/v2"), "{path}");
            assert!(path.starts_with('/'), "{path}");
            assert_eq!(Endpoint::from_path(path), Some(endpoint));
        }
        assert_eq!(Endpoint::from_path("/terminal/shutdown"), None);
        assert_eq!(Endpoint::from_path("/v3/terminal/shutdown"), None);
        assert_eq!(Endpoint::from_path("/terminal/fpss/status"), None);
        assert_eq!(Endpoint::from_path(""), None);
        // Every path is distinct.
        let mut paths: Vec<_> = Endpoint::ALL.iter().map(|e| e.path()).collect();
        paths.sort_unstable();
        paths.dedup();
        assert_eq!(paths.len(), Endpoint::ALL.len());
    }

    #[test]
    fn the_stock_paths_are_the_four_a_value_plan_covers() {
        assert_eq!(Endpoint::ALL.len(), 19);
        for (endpoint, path, need) in [
            (
                Endpoint::StockSnapshotQuote,
                "/stock/snapshot/quote",
                "stock quotes (Stocks Value or better)",
            ),
            (
                Endpoint::StockSnapshotOhlc,
                "/stock/snapshot/ohlc",
                "stock prices (Stocks Value or better)",
            ),
            (
                Endpoint::StockHistoryEod,
                "/stock/history/eod",
                "stock end-of-day data",
            ),
            (
                Endpoint::StockAtTimeQuote,
                "/stock/at_time/quote",
                "historical stock quotes (Stocks Value or better)",
            ),
        ] {
            assert_eq!(endpoint.path(), path);
            assert_eq!(endpoint.subscription_need(), need);
            assert!(!endpoint.is_per_contract(), "{path}");
        }
        // Both need Stocks Standard: never asked for.
        assert_eq!(Endpoint::from_path("/stock/snapshot/trade"), None);
        assert_eq!(Endpoint::from_path("/stock/snapshot/market_value"), None);
    }

    #[test]
    fn the_index_day_range_is_a_live_flat_endpoint_needing_what_the_price_needs() {
        let ohlc = Endpoint::IndexSnapshotOhlc;
        assert_eq!(ohlc.path(), "/index/snapshot/ohlc");
        assert_eq!(
            ohlc.subscription_need(),
            Endpoint::IndexSnapshotPrice.subscription_need()
        );
        assert!(!ohlc.is_history() && !ohlc.is_per_contract());
    }

    #[test]
    fn history_endpoints_get_the_long_timeout() {
        assert!(Endpoint::OptionAtTimeQuote.is_history());
        assert!(Endpoint::IndexAtTimePrice.is_history());
        assert!(Endpoint::OptionListContractsQuote.is_history());
        assert!(Endpoint::OptionHistoryGreeksAll.is_history());
        assert!(Endpoint::StockHistoryEod.is_history());
        assert!(Endpoint::StockAtTimeQuote.is_history());
        assert!(!Endpoint::OptionSnapshotQuote.is_history());
        assert!(!Endpoint::StockSnapshotQuote.is_history());
        assert!(!Endpoint::StockSnapshotOhlc.is_history());
        assert!(!Endpoint::IndexHistoryEod.is_history());
        assert!(!Endpoint::MddsStatus.is_history());
    }

    #[test]
    fn queries_encode_in_order_with_vendor_spellings() {
        let expiry = NaiveDate::from_ymd_opt(2026, 9, 18).unwrap();
        let q = Query::new()
            .symbol("SPXW")
            .expiration(expiry)
            .strike(dec!(6400))
            .right(Right::Call);
        assert_eq!(
            q.encode(),
            "symbol=SPXW&expiration=20260918&strike=6400.000&right=call"
        );
        let q = Query::new().symbols(&["SPX", "SPXW"]).date("date", expiry);
        assert_eq!(q.encode(), "symbol=SPX,SPXW&date=20260918");
        let q = Query::new()
            .date("start_date", expiry)
            .time("time_of_day", NaiveTime::from_hms_opt(9, 30, 0).unwrap())
            .param("interval", "1m")
            .right(Right::Put)
            .strike(dec!(6402.5));
        assert_eq!(
            q.encode(),
            "start_date=20260918&time_of_day=09:30:00.000&interval=1m&right=put&strike=6402.500"
        );
        assert_eq!(Query::new().encode(), "");
    }
}
