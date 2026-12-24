//! A stock's price: live, and at a past instant.
//!
//! An index has a level; a stock has a quote and a last trade, on a venue the
//! subscription may or may not cover, so three things need deciding here:
//!
//! * **Which venue.** The vendor serves stock snapshots from `nqb` (real-time,
//!   Stocks Standard and up) or `utp_cta` (15 minutes late, Stocks Value).
//!   `nqb` is asked first; a refusal moves to `utp_cta` and is remembered
//!   for the life of the client, so a Value plan spends one refused pair, not
//!   one per refresh. A real Stocks Value terminal (seen 2026-12-22) refuses
//!   `nqb` with HTTP **400** and "Real time data unavailable with current
//!   stock subscription. … specify "venue=utp_cta" for 15 minute delayed
//!   data" — not the 403 of every other tier refusal — so a 400 counts as a
//!   refusal of the venue here ([`venue_refused`]).
//! * **Whether the price is delayed.** It is when it came from `utp_cta` — and
//!   also when the newest row is [`DELAYED_AFTER_MINUTES`] old while the
//!   session is open, in case some terminal answers `nqb` late instead of
//!   refusing it. The sentence is
//!   [`ThetaDataStatus::delayed_spot`](super::ThetaDataStatus::delayed_spot).
//! * **Which number is the price** ([`stock_price`]). The mid of a quote is
//!   the best one while the market is open and tight. Outside the session the
//!   quote can be absurd (the vendor's own sample is 12.40 x 37.18), so the
//!   day's last trade stands in.
//!
//! The past is `/stock/at_time/quote` on `utp_cta` (the historical tape), and
//! the end-of-day report at or after the close.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use chrono::{DateTime, Duration, NaiveDateTime, Utc};
use rust_decimal::Decimal;
use wingspan_core::calendar::{close_time, is_trading_day, open_time};
use wingspan_core::contract::share_class;
use wingspan_core::market::UnderlyingQuote;

use super::history::Minute;
use super::wire::{ny_to_utc, utc_to_ny, OhlcRow, QuoteRow};
use super::{lock, refused, Endpoint, HistoryKey, Query, ThetaData};
use crate::error::{MarketDataError, Result};
use crate::provider::THETADATA;
use crate::source::DayRange;

/// The real-time venue (Nasdaq Basic; Stocks Standard and up).
pub(super) const REAL_TIME_VENUE: &str = "nqb";
/// The consolidated tape: 15 minutes late live, and the historical venue.
pub(super) const CONSOLIDATED_VENUE: &str = "utp_cta";

/// A live row at least this old while the session is open is a delayed one:
/// just under the vendor's fifteen minutes.
const DELAYED_AFTER_MINUTES: i64 = 14;

/// The widest quote whose mid is a price, as a fraction of the mid (1 %).
fn widest_quote() -> Decimal {
    Decimal::new(1, 2)
}

/// Whether `at` (New York) is inside a regular session.
fn in_session(at: NaiveDateTime) -> bool {
    is_trading_day(at.date()) && at.time() >= open_time() && at.time() < close_time(at.date())
}

/// The mid of a two-sided, uncrossed quote and its width.
fn mid_and_width(row: &QuoteRow) -> Option<(Decimal, Decimal)> {
    match (row.bid, row.ask) {
        (Some(bid), Some(ask)) if bid > Decimal::ZERO && ask >= bid => {
            Some((((bid + ask) / Decimal::TWO).normalize(), ask - bid))
        }
        _ => None,
    }
}

/// The price of a stock and the time it is from: the mid of a tight quote made
/// inside the regular session, else the day's last trade (which may be
/// reported as 0, and is then no price), else the mid of whatever quote there
/// is, else none.
pub(super) fn stock_price(
    quote: Option<&QuoteRow>,
    ohlc: Option<&OhlcRow>,
) -> Option<(Decimal, Option<NaiveDateTime>)> {
    let mid = quote.and_then(|row| mid_and_width(row).map(|(mid, width)| (row, mid, width)));
    if let Some((row, mid, width)) = mid {
        if row.timestamp.is_some_and(in_session) && width <= mid * widest_quote() {
            return Some((mid, row.timestamp));
        }
    }
    ohlc.and_then(|row| {
        row.close
            .filter(|close| *close > Decimal::ZERO)
            .map(|close| (close.normalize(), row.timestamp))
    })
    .or_else(|| mid.map(|(row, mid, _)| (mid, row.timestamp)))
}

/// Whether the newest row of a live answer is too old to be real time. Only
/// while the session is open: after it every row is old, on any plan.
fn delayed_by_age(newest: Option<NaiveDateTime>, now: NaiveDateTime) -> bool {
    in_session(now) && newest.is_some_and(|t| now - t >= Duration::minutes(DELAYED_AFTER_MINUTES))
}

/// How the terminal's stock endpoints spell `underlying`: `BRK.B` for a share
/// class (unverified against a real terminal), else as it is. The option
/// root stays the joined form.
pub(super) fn stock_symbol(underlying: &str) -> String {
    share_class(underlying).map_or_else(
        || underlying.to_string(),
        |(base, class)| format!("{base}.{class}"),
    )
}

/// Whether the real-time venue was refused: a tier refusal, or the HTTP 400 a
/// real Stocks Value terminal answers `venue=nqb` with. A 400 about anything
/// else is answered the same way by the delayed venue, whose error then
/// stands, and nothing is remembered.
fn venue_refused(err: &MarketDataError) -> bool {
    refused(err) || matches!(err, MarketDataError::Http { status: 400, .. })
}

/// The rows of one venue: each endpoint's own outcome.
struct VenueRows {
    quote: Result<Option<QuoteRow>>,
    ohlc: Result<Option<OhlcRow>>,
}

impl VenueRows {
    fn is_refused(&self) -> bool {
        self.quote.as_ref().is_err_and(venue_refused)
            || self.ohlc.as_ref().is_err_and(venue_refused)
    }
}

impl ThetaData {
    async fn venue_rows(&self, underlying: &str, venue: &'static str) -> VenueRows {
        let query = || {
            Query::new()
                .symbol(&stock_symbol(underlying))
                .param("venue", venue)
        };
        let (quote, ohlc) = futures::join!(
            self.rows::<QuoteRow>(Endpoint::StockSnapshotQuote, query()),
            self.rows::<OhlcRow>(Endpoint::StockSnapshotOhlc, query())
        );
        VenueRows {
            quote: quote.map(|rows| rows.into_iter().max_by_key(|r| r.timestamp)),
            ohlc: ohlc.map(|rows| rows.into_iter().max_by_key(|r| r.timestamp)),
        }
    }

    /// The live price of a stock, and the sentence that goes with it when it
    /// is a delayed one.
    pub(super) async fn stock_spot(
        &self,
        underlying: &str,
    ) -> Result<(UnderlyingQuote, Option<String>)> {
        let mut consolidated = self.stocks_delayed.load(Ordering::SeqCst);
        let mut rows = if consolidated {
            self.venue_rows(underlying, CONSOLIDATED_VENUE).await
        } else {
            self.venue_rows(underlying, REAL_TIME_VENUE).await
        };
        if !consolidated && rows.is_refused() {
            consolidated = true;
            rows = self.venue_rows(underlying, CONSOLIDATED_VENUE).await;
            if rows.quote.is_ok() || rows.ohlc.is_ok() {
                // Remembered only once the delayed venue has answered: that
                // is what proves the refusal was about the venue.
                self.stocks_delayed.store(true, Ordering::SeqCst);
            }
        }
        let (quote, ohlc) = match (rows.quote, rows.ohlc) {
            // Neither answered: the quote's sentence (for a plan without
            // stocks, what the subscription lacks).
            (Err(err), Err(_)) => return Err(err),
            (quote, ohlc) => {
                for err in [quote.as_ref().err(), ohlc.as_ref().err()]
                    .into_iter()
                    .flatten()
                {
                    tracing::debug!(%err, underlying, "half of a thetadata stock price failed");
                }
                (quote.ok().flatten(), ohlc.ok().flatten())
            }
        };
        if let Some(range) = ohlc.as_ref().and_then(OhlcRow::day_range) {
            lock(&self.stock_ranges).insert(underlying.to_string(), range);
        }
        let Some((last, at)) = stock_price(quote.as_ref(), ohlc.as_ref()) else {
            return Err(MarketDataError::NoData {
                provider: THETADATA,
                detail: format!("the {underlying} stock price"),
            });
        };
        let newest = quote
            .and_then(|r| r.timestamp)
            .max(ohlc.and_then(|r| r.timestamp));
        let now = self.clock.now();
        let delayed = consolidated || delayed_by_age(newest, utc_to_ny(now));
        let as_of = at.map_or(now, ny_to_utc);
        let change = self.day_change(underlying, last, as_of).await;
        Ok((
            UnderlyingQuote {
                symbol: underlying.to_string(),
                last,
                change,
                as_of,
            },
            delayed.then(|| {
                format!("{underlying} price is 15 minutes delayed (your Theta Data stock plan)")
            }),
        ))
    }

    /// The day range of the last bar [`ThetaData::stock_spot`] read for
    /// `underlying`: never a request of its own, so the venue is decided in one
    /// place.
    pub(super) fn stock_day_range(&self, underlying: &str) -> Result<DayRange> {
        lock(&self.stock_ranges)
            .get(underlying)
            .cloned()
            .ok_or_else(|| MarketDataError::NoData {
                provider: THETADATA,
                detail: format!("the {underlying} day range"),
            })
    }

    // ----------------------------------------------------------- history

    /// The consolidated quote of one past minute; kept once the minute is
    /// over and the answer is not empty.
    async fn stock_rows_at(&self, underlying: &str, when: Minute) -> Result<Arc<Vec<QuoteRow>>> {
        let key: HistoryKey = (
            Endpoint::StockAtTimeQuote,
            underlying.to_string(),
            None,
            None,
            when.date,
            when.time,
        );
        if let Some(hit) = self.cached::<Vec<QuoteRow>>(&key) {
            return Ok(hit);
        }
        let rows: Vec<QuoteRow> = self
            .rows(
                Endpoint::StockAtTimeQuote,
                Query::new()
                    .symbol(&stock_symbol(underlying))
                    .param("venue", CONSOLIDATED_VENUE)
                    .date("start_date", when.date)
                    .date("end_date", when.date)
                    .time("time_of_day", when.time),
            )
            .await
            .map_err(|err| {
                if refused(&err) {
                    Self::no_history(format!(
                        "{underlying} stock history needs Stocks Value (from 2021-01-01) or \
                         better"
                    ))
                } else {
                    err
                }
            })?;
        let rows = Arc::new(rows);
        if !rows.is_empty() && self.is_settled(when) {
            self.remember(key, rows.clone(), rows.len());
        }
        Ok(rows)
    }

    /// The price of a stock at a past instant. At or after the close it is the
    /// session's close from the end-of-day report; when there is none yet (or
    /// it cannot be had) the last quote at the closing bell stands in, never
    /// an after-hours one.
    pub(super) async fn stock_price_at(
        &self,
        underlying: &str,
        at: DateTime<Utc>,
    ) -> Result<Decimal> {
        let when = Minute::of(at);
        let bell = close_time(when.date);
        let mut asked = when.traded();
        if is_trading_day(when.date) && when.time >= bell {
            match self.eod_close(underlying, when.date).await {
                Ok(Some(close)) => return Ok(close),
                Ok(None) => {}
                Err(err) => tracing::debug!(%err, underlying, "thetadata stock close failed"),
            }
            asked.time = bell;
        }
        let rows = self.stock_rows_at(underlying, asked).await?;
        rows.iter()
            .rev()
            .find_map(|row| stock_price(Some(row), None))
            .map(|(price, _)| price)
            .ok_or_else(|| Self::no_history(format!("no {underlying} price at {}", when.said())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use rust_decimal_macros::dec;

    fn at(h: u32, m: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 9, 1)
            .unwrap()
            .and_hms_opt(h, m, 0)
            .unwrap()
    }

    fn quote(bid: Decimal, ask: Decimal, t: NaiveDateTime) -> QuoteRow {
        QuoteRow {
            bid: Some(bid),
            ask: Some(ask),
            timestamp: Some(t),
            ..QuoteRow::default()
        }
    }

    fn trade(close: Decimal, t: NaiveDateTime) -> OhlcRow {
        OhlcRow {
            close: Some(close),
            timestamp: Some(t),
            ..OhlcRow::default()
        }
    }

    #[test]
    fn a_tight_quote_in_the_session_is_the_price_and_else_the_last_trade() {
        let last = trade(dec!(24.90), at(15, 59));
        let price = |q: &QuoteRow| stock_price(Some(q), Some(&last)).unwrap();
        let tight = quote(dec!(24.99), dec!(25.01), at(12, 0));
        assert_eq!(price(&tight), (dec!(25), Some(at(12, 0))));
        // Exactly 1 % still counts; more does not.
        assert_eq!(
            price(&quote(dec!(99.5), dec!(100.5), at(12, 0))).0,
            dec!(100)
        );
        assert_eq!(
            price(&quote(dec!(99.4), dec!(100.6), at(12, 0))).0,
            dec!(24.9)
        );
        // The vendor's own after-hours sample.
        let absurd = quote(dec!(12.40), dec!(37.18), at(19, 58));
        assert_eq!(price(&absurd), (dec!(24.9), Some(at(15, 59))));
        // Tight but after the close, crossed, one-sided, or of no known time.
        for q in [
            quote(dec!(24.99), dec!(25.01), at(16, 0)),
            quote(dec!(25.01), dec!(24.99), at(12, 0)),
            quote(dec!(0), dec!(25.01), at(12, 0)),
            QuoteRow {
                timestamp: None,
                ..tight.clone()
            },
        ] {
            assert_eq!(price(&q).0, dec!(24.9), "{q:?}");
        }
    }

    #[test]
    fn without_a_last_trade_any_uncrossed_mid_is_better_than_nothing() {
        let zero = trade(dec!(0), at(9, 31));
        let absurd = quote(dec!(12.40), dec!(37.18), at(19, 58));
        assert_eq!(
            stock_price(Some(&absurd), Some(&zero)),
            Some((dec!(24.79), Some(at(19, 58))))
        );
        assert_eq!(stock_price(Some(&absurd), None).unwrap().0, dec!(24.79));
        let crossed = quote(dec!(2), dec!(1), at(12, 0));
        assert_eq!(stock_price(Some(&crossed), Some(&zero)), None);
        assert_eq!(stock_price(None, None), None);
    }

    #[test]
    fn an_old_row_is_a_delayed_one_only_while_the_market_is_open() {
        assert!(delayed_by_age(Some(at(11, 45)), at(12, 0)));
        assert!(delayed_by_age(Some(at(11, 46)), at(12, 0)));
        assert!(!delayed_by_age(Some(at(11, 47)), at(12, 0)));
        assert!(!delayed_by_age(Some(at(15, 59)), at(18, 0)));
        assert!(!delayed_by_age(Some(at(9, 0)), at(9, 29)));
        assert!(!delayed_by_age(None, at(12, 0)));
    }

    #[test]
    fn share_classes_are_spelled_with_a_dot() {
        assert_eq!(stock_symbol("BRKB"), "BRK.B");
        assert_eq!(stock_symbol("AAPL"), "AAPL");
    }
}
