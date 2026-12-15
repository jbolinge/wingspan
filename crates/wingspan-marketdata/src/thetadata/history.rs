//! Time travel through the Theta Terminal: the [`HistorySource`] half.
//!
//! The date/time bar asks "what was the market at `at`?". The terminal can
//! answer for any minute of its subscription's history, so the shape is the
//! live half's, with a date and a time of day on every request:
//!
//! * **One whole-expiry request per `(root, expiry)`**, never one per leg —
//!   `/option/at_time/quote` with `start_date = end_date = D` and
//!   `time_of_day = HH:MM:00.000` (New York). Minute boundaries only: the
//!   vendor warns a sub-minute time "may cause the request to hang", so an
//!   instant off the grid is floored to its minute.
//! * **Every answer is stamped `as_of = at`** — the quote *is* the market at
//!   that instant (the [`HistorySource`] rule). The row's own timestamp (the
//!   real quote time, at or before `at`) is not used.
//! * **The open prints late.** At exactly 09:30:00 the index has usually not
//!   printed and OPRA sends `0 x 0` quotes, so a 09:30 spot — or an options
//!   group whose every row is `0 x 0` — is asked once more at 09:31.
//! * **The past never changes**, so the parsed answers are kept in the
//!   client's bounded LRU ([`HistoryCache`](super::HistoryCache)): stepping
//!   back and forth through the bar costs nothing the second time. An error
//!   is never kept, nor an answer for a minute that has not finished, nor
//!   the listing of today (it is still being built).
//! * **A request the terminal cannot serve is
//!   [`MarketDataError::NoHistory`]** with a sentence that says what was
//!   asked in New York time — including a 471, which here may only mean the
//!   date is before the subscription's first one (RESEARCH §8.11). The app
//!   shows the sentence and stays where it was.
//!
//! Greeks (`greeks = "thetadata"`) ride beside the quotes through the same
//! sticky tier the live half learns ([`ThetaData::greeks_for`]); they are
//! best-effort, so a failure leaves the quotes without hints and one
//! remembered sentence in the status.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Timelike, Utc};
use futures::future::join_all;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use wingspan_core::calendar::{market_date, previous_trading_day};
use wingspan_core::contract::{
    index_proxy, settlement_for_root, OptionContract, Right, Settlement,
};
use wingspan_core::market::{Health, OptionQuote, UnderlyingQuote};

use super::live::{GreeksByStrike, GreeksCall};
use super::wire::{ny_to_utc, utc_to_ny, ContractRows, ListContractRow, PriceRow, QuoteRow};
use super::{Endpoint, HistoryKey, Query, ThetaData};
use crate::error::{MarketDataError, Result};
use crate::history::HistorySource;
use crate::provider::THETADATA;
use crate::source::{ChainExpiry, LIST_CHAINS, QUOTE_CHAINS};

/// The regular session's first minute: the one whose prints are late.
const OPEN: NaiveTime = match NaiveTime::from_hms_opt(9, 30, 0) {
    Some(t) => t,
    None => NaiveTime::MIN,
};

/// One minute of one New York day — what a history request is asked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Minute {
    date: NaiveDate,
    time: NaiveTime,
}

impl Minute {
    /// `at` in New York time, floored to its minute.
    fn of(at: DateTime<Utc>) -> Self {
        let ny = utc_to_ny(at);
        let time = NaiveTime::from_hms_opt(ny.hour(), ny.minute(), 0).unwrap_or(NaiveTime::MIN);
        Self {
            date: ny.date(),
            time,
        }
    }

    /// The same day, one minute later (the open's retry).
    fn next(self) -> Self {
        Self {
            date: self.date,
            time: self.time + Duration::minutes(1),
        }
    }

    /// `2026-08-31 12:00 New York time`
    fn said(self) -> String {
        format!(
            "{} {} New York time",
            self.date.format("%Y-%m-%d"),
            self.time.format("%H:%M")
        )
    }

    fn is_open(self) -> bool {
        self.time == OPEN
    }

    /// The instant this minute ends.
    fn ends(self) -> DateTime<Utc> {
        ny_to_utc(self.date.and_time(self.time)) + Duration::minutes(1)
    }
}

/// The requested contracts of one group, by normalized strike and right.
type Wanted = BTreeMap<(Decimal, Right), Vec<OptionContract>>;

type QuoteEntries = Arc<Vec<ContractRows<QuoteRow>>>;

impl ThetaData {
    // ------------------------------------------------------------ errors

    fn no_history(detail: String) -> MarketDataError {
        MarketDataError::NoHistory {
            provider: THETADATA,
            detail,
        }
    }

    /// A 471 in history is "not in your subscription" at that minute (it may
    /// only be that the date is before the subscription's first one); every
    /// other error passes through.
    fn history_error(endpoint: Endpoint, err: MarketDataError, when: Minute) -> MarketDataError {
        match err {
            MarketDataError::Http { status: 471, .. } => Self::no_history(format!(
                "{} at {} is not in your Theta Data subscription",
                endpoint.subscription_need(),
                when.said()
            )),
            other => other,
        }
    }

    /// A history attempt finished: the terminal answering (or not) is what
    /// the status keeps; a day it has no data for is not a fault of it.
    fn note_options<T>(&self, result: &Result<T>) {
        match result {
            Err(err) if err.is_no_history() => {}
            other => self.record_options(other.as_ref().map(|_| ())),
        }
    }

    // ------------------------------------------------------------- cache

    /// Whether the answer for `when` can no longer change: its minute is over.
    fn is_settled(&self, when: Minute) -> bool {
        when.ends() <= self.clock().now()
    }

    fn cached<T: std::any::Any + Send + Sync>(&self, key: &HistoryKey) -> Option<Arc<T>> {
        let hit = self.history_cache().get::<T>(key);
        hit
    }

    /// Keep `value`, which holds `rows` rows (contracts, prints,
    /// expirations): the cache is bounded by rows as well as entries.
    fn remember<T: std::any::Any + Send + Sync>(
        &self,
        key: HistoryKey,
        value: Arc<T>,
        rows: usize,
    ) {
        self.history_cache().put(key, value, rows);
    }

    // ------------------------------------------------------------ groups

    /// Whether a history request can quote `contract` at `date`: an SPX/SPXW
    /// contract (never XSP — it is priced off SPXW), not yet expired, and not
    /// an AM contract on its own expiry date (no data that day).
    fn quotable_on(contract: &OptionContract, date: NaiveDate) -> bool {
        if contract.is_proxied() || contract.expiry < date {
            return false;
        }
        match settlement_for_root(&contract.underlying, &contract.root) {
            None => false,
            Some(Settlement::Am) => contract.expiry != date,
            Some(Settlement::Pm) => true,
        }
    }

    /// One `(root, expiry)` at one minute: the whole-expiry NBBO. Kept per
    /// minute once the minute is over; an empty answer is not kept.
    async fn at_time_entries(
        &self,
        root: &str,
        expiry: NaiveDate,
        when: Minute,
    ) -> Result<QuoteEntries> {
        let key: HistoryKey = (
            Endpoint::OptionAtTimeQuote,
            root.to_string(),
            Some(expiry),
            when.date,
            when.time,
        );
        if let Some(hit) = self.cached::<Vec<ContractRows<QuoteRow>>>(&key) {
            return Ok(hit);
        }
        let entries = self
            .contract_rows::<QuoteRow>(
                Endpoint::OptionAtTimeQuote,
                Query::new()
                    .symbol(root)
                    .expiration(expiry)
                    .date("start_date", when.date)
                    .date("end_date", when.date)
                    .time("time_of_day", when.time),
            )
            .await
            .map_err(|err| Self::history_error(Endpoint::OptionAtTimeQuote, err, when))?;
        let entries = Arc::new(entries);
        if !entries.is_empty() && self.is_settled(when) {
            self.remember(key, entries.clone(), entries.len());
        }
        Ok(entries)
    }

    /// The group at `when`, and the minute it was really taken at: at
    /// exactly 09:30 an answer with no market in it is asked again at 09:31.
    async fn at_time_group(
        &self,
        root: &str,
        expiry: NaiveDate,
        when: Minute,
    ) -> Result<(QuoteEntries, Minute)> {
        let entries = self.at_time_entries(root, expiry, when).await?;
        if when.is_open() && !Self::has_market(&entries) {
            let later = when.next();
            match self.at_time_entries(root, expiry, later).await {
                Ok(retry) if !retry.is_empty() => return Ok((retry, later)),
                Err(err) if entries.is_empty() => return Err(err),
                _ => {}
            }
        }
        Ok((entries, when))
    }

    /// Whether any row of the answer has a bid or an ask.
    fn has_market(entries: &[ContractRows<QuoteRow>]) -> bool {
        let positive = |v: Option<Decimal>| v.is_some_and(|d| d > Decimal::ZERO);
        entries.iter().any(|e| {
            e.data
                .last()
                .is_some_and(|row| positive(row.bid) || positive(row.ask))
        })
    }

    /// Theta Data's greeks for one group at one minute (`thetadata` mode
    /// only; `computed` asks nothing). Kept per minute like the quotes, but
    /// only a non-empty answer.
    async fn greeks_at(&self, root: &str, expiry: NaiveDate, when: Minute) -> GreeksByStrike {
        let key: HistoryKey = (
            Endpoint::OptionHistoryGreeksFirstOrder,
            root.to_string(),
            Some(expiry),
            when.date,
            when.time,
        );
        if let Some(hit) = self.cached::<GreeksByStrike>(&key) {
            return (*hit).clone();
        }
        let greeks = self
            .greeks_for(
                GreeksCall::History {
                    date: when.date,
                    at: when.time,
                },
                root,
                expiry,
            )
            .await;
        if !greeks.is_empty() && self.is_settled(when) {
            self.remember(key, Arc::new(greeks.clone()), greeks.len());
        }
        greeks
    }

    /// One group, quotes and greeks together, as `(entries, greeks)`.
    async fn group_at(
        &self,
        root: &str,
        expiry: NaiveDate,
        when: Minute,
    ) -> Result<(QuoteEntries, GreeksByStrike)> {
        let quotes = self.at_time_group(root, expiry, when);
        let greeks = self.greeks_at(root, expiry, when);
        let (quotes, greeks) = futures::join!(quotes, greeks);
        let (entries, used) = quotes?;
        // The open's retry moved the quotes a minute on: so do the greeks.
        let greeks = if used == when {
            greeks
        } else {
            self.greeks_at(root, expiry, used).await
        };
        Ok((entries, greeks))
    }

    fn entry_in(entry: &ContractRows<QuoteRow>, root: &str, expiry: NaiveDate) -> bool {
        entry.contract.symbol == root && entry.contract.expiration == expiry
    }

    async fn quote_group_at(
        &self,
        root: &str,
        expiry: NaiveDate,
        wanted: &Wanted,
        when: Minute,
        at: DateTime<Utc>,
    ) -> Result<Vec<OptionQuote>> {
        let (entries, greeks) = self.group_at(root, expiry, when).await?;
        let mut out = Vec::new();
        for entry in entries.iter().filter(|e| Self::entry_in(e, root, expiry)) {
            let key = (entry.contract.strike.normalize(), entry.contract.right);
            let (Some(contracts), Some(row)) = (wanted.get(&key), entry.data.last()) else {
                continue;
            };
            for contract in contracts {
                let mut quote = Self::quote_from_row(contract, row, at);
                quote.greeks_hint = greeks.get(&key).copied();
                out.push(quote);
            }
        }
        Ok(out)
    }

    async fn quotes_at_inner(
        &self,
        contracts: &[OptionContract],
        at: DateTime<Utc>,
    ) -> Result<Vec<OptionQuote>> {
        let when = Minute::of(at);
        let mut groups: BTreeMap<(String, NaiveDate), Wanted> = BTreeMap::new();
        for contract in contracts.iter().filter(|c| Self::quotable_on(c, when.date)) {
            let same = groups
                .entry((contract.root.clone(), contract.expiry))
                .or_default()
                .entry((contract.strike.normalize(), contract.right))
                .or_default();
            if !same.contains(contract) {
                same.push(contract.clone());
            }
        }
        if groups.is_empty() {
            // Nothing the terminal could be asked about (expired, XSP, ...):
            // not quoted, which the chain reports as missing quotes.
            return Ok(Vec::new());
        }
        let answers =
            join_all(groups.iter().map(|((root, expiry), wanted)| {
                self.quote_group_at(root, *expiry, wanted, when, at)
            }))
            .await;
        let mut out = Vec::with_capacity(contracts.len());
        for answer in answers {
            out.extend(answer?);
        }
        if out.is_empty() {
            return Err(Self::no_history(format!(
                "no option quotes at {}",
                when.said()
            )));
        }
        Ok(out)
    }

    // -------------------------------------------------------------- spot

    /// The index rows of one minute; kept once the minute is over and the
    /// answer is not empty.
    async fn price_rows(&self, underlying: &str, when: Minute) -> Result<Arc<Vec<PriceRow>>> {
        let key: HistoryKey = (
            Endpoint::IndexAtTimePrice,
            underlying.to_string(),
            None,
            when.date,
            when.time,
        );
        if let Some(hit) = self.cached::<Vec<PriceRow>>(&key) {
            return Ok(hit);
        }
        let rows: Vec<PriceRow> = self
            .rows(
                Endpoint::IndexAtTimePrice,
                Query::new()
                    .symbol(underlying)
                    .date("start_date", when.date)
                    .date("end_date", when.date)
                    .time("time_of_day", when.time),
            )
            .await
            .map_err(|err| Self::history_error(Endpoint::IndexAtTimePrice, err, when))?;
        let rows = Arc::new(rows);
        if !rows.is_empty() && self.is_settled(when) {
            self.remember(key, rows.clone(), rows.len());
        }
        Ok(rows)
    }

    fn positive_price(rows: &[PriceRow]) -> Option<Decimal> {
        rows.iter()
            .filter_map(|r| r.price)
            .find(|p| *p > Decimal::ZERO)
    }

    async fn spot_at_inner(&self, underlying: &str, at: DateTime<Utc>) -> Result<UnderlyingQuote> {
        let when = Minute::of(at);
        let mut last = Self::positive_price(&self.price_rows(underlying, when).await?);
        if last.is_none() && when.is_open() {
            // The first print lands just after the bell.
            last = Self::positive_price(&self.price_rows(underlying, when.next()).await?);
        }
        let Some(last) = last else {
            return Err(Self::no_history(format!(
                "no {underlying} index level at {}",
                when.said()
            )));
        };
        let previous = previous_trading_day(when.date);
        let change = match self.eod_close(previous).await {
            Ok(Some(close)) => Some(last - close),
            Ok(None) => None,
            Err(err) => {
                tracing::debug!(%err, %previous, "thetadata prior close failed");
                None
            }
        };
        Ok(UnderlyingQuote {
            symbol: underlying.to_string(),
            last,
            change,
            as_of: at,
        })
    }

    // ------------------------------------------------------- expirations

    /// `/option/list/contracts/quote` for the roots of `underlying`: both in
    /// one request, or — when the terminal refuses the comma form (473/475)
    /// — one request per root.
    async fn listed_contracts(
        &self,
        roots: &[String],
        date: NaiveDate,
    ) -> Result<Vec<ListContractRow>> {
        let names: Vec<&str> = roots.iter().map(String::as_str).collect();
        let together = self
            .rows::<ListContractRow>(
                Endpoint::OptionListContractsQuote,
                Query::new().symbols(&names).date("date", date),
            )
            .await;
        match together {
            Err(MarketDataError::Http {
                status: 473 | 475, ..
            }) if roots.len() > 1 => {
                let answers = join_all(roots.iter().map(|root| {
                    self.rows::<ListContractRow>(
                        Endpoint::OptionListContractsQuote,
                        Query::new().symbol(root).date("date", date),
                    )
                }))
                .await;
                let mut out = Vec::new();
                for answer in answers {
                    out.extend(answer?);
                }
                Ok(out)
            }
            other => other,
        }
    }

    async fn expirations_at_inner(
        &self,
        underlying: &str,
        at: DateTime<Utc>,
    ) -> Result<Vec<ChainExpiry>> {
        let when = Minute::of(at);
        let date = when.date;
        let key: HistoryKey = (
            Endpoint::OptionListContractsQuote,
            underlying.to_string(),
            None,
            date,
            NaiveTime::MIN,
        );
        if let Some(hit) = self.cached::<Vec<ChainExpiry>>(&key) {
            return Ok((*hit).clone());
        }
        let mut roots = Self::underlying_roots(underlying).to_vec();
        roots.dedup();
        let rows = self
            .listed_contracts(&roots, date)
            .await
            .map_err(|err| Self::history_error(Endpoint::OptionListContractsQuote, err, when))?;
        let mut out = Vec::new();
        for row in rows {
            if row.expiration < date || !roots.contains(&row.symbol) {
                continue;
            }
            let Some(settlement) = settlement_for_root(underlying, &row.symbol) else {
                continue;
            };
            out.push(ChainExpiry {
                expiry: row.expiration,
                kind: Self::expiry_kind(underlying, &row.symbol, row.expiration),
                root: row.symbol,
                settlement,
            });
        }
        out.sort();
        out.dedup_by(|a, b| a.expiry == b.expiry && a.root == b.root);
        if out.is_empty() {
            return Err(Self::no_history(format!(
                "no listed {underlying} options on {}",
                date.format("%Y-%m-%d")
            )));
        }
        // Today's listing is still being built; every earlier day is final.
        if date < market_date(self.clock().now()) {
            self.remember(key, Arc::new(out.clone()), out.len());
        }
        Ok(out)
    }

    // ------------------------------------------------------------- chain

    async fn chain_at_inner(
        &self,
        underlying: &str,
        expiry: &ChainExpiry,
        at: DateTime<Utc>,
    ) -> Result<Vec<OptionQuote>> {
        let when = Minute::of(at);
        let root = expiry.root.as_str();
        let none = || {
            Self::no_history(format!(
                "no {root} {} quotes at {}",
                expiry.expiry.format("%Y-%m-%d"),
                when.said()
            ))
        };
        if expiry.expiry < when.date
            || !Self::underlying_roots(underlying).iter().any(|r| r == root)
        {
            return Err(none());
        }
        let (entries, greeks) = self.group_at(root, expiry.expiry, when).await?;
        let mut out = Vec::new();
        for entry in entries
            .iter()
            .filter(|e| Self::entry_in(e, root, expiry.expiry))
        {
            let Some(row) = entry.data.last() else {
                continue;
            };
            let key = (entry.contract.strike.normalize(), entry.contract.right);
            let contract = OptionContract {
                underlying: underlying.to_string(),
                root: root.to_string(),
                expiry: expiry.expiry,
                settlement: expiry.settlement,
                strike: key.0,
                right: key.1,
                multiplier: 100,
            };
            let mut quote = Self::quote_from_row(&contract, row, at);
            quote.greeks_hint = greeks.get(&key).copied();
            out.push(quote);
        }
        if out.is_empty() {
            return Err(none());
        }
        out.sort_by(|a, b| a.contract.cmp(&b.contract));
        Ok(out)
    }
}

#[async_trait]
impl HistorySource for ThetaData {
    fn name(&self) -> &'static str {
        THETADATA
    }

    fn health(&self) -> Health {
        self.status().health()
    }

    async fn spot_at(&self, underlying: &str, at: DateTime<Utc>) -> Result<UnderlyingQuote> {
        let result = self.spot_at_inner(underlying, at).await;
        match &result {
            Err(err) if err.is_no_history() => {}
            other => self.record_spot(other.as_ref().map(|_| ())),
        }
        result
    }

    async fn quotes_at(
        &self,
        contracts: &[OptionContract],
        at: DateTime<Utc>,
    ) -> Result<Vec<OptionQuote>> {
        if contracts.is_empty() {
            return Ok(Vec::new());
        }
        let result = self.quotes_at_inner(contracts, at).await;
        if result.as_ref().map_or(true, |quotes| !quotes.is_empty()) {
            self.note_options(&result);
        }
        result
    }

    async fn expirations_at(
        &self,
        underlying: &str,
        at: DateTime<Utc>,
    ) -> Result<Vec<ChainExpiry>> {
        if index_proxy(underlying).is_some() {
            return Err(MarketDataError::Unsupported {
                provider: THETADATA,
                what: LIST_CHAINS,
            });
        }
        let result = self.expirations_at_inner(underlying, at).await;
        self.note_options(&result);
        result
    }

    /// The whole expiry, whatever the window: one request answers it all.
    async fn chain_at(
        &self,
        underlying: &str,
        expiry: &ChainExpiry,
        _window: Option<(Decimal, Decimal)>,
        at: DateTime<Utc>,
    ) -> Result<Vec<OptionQuote>> {
        if index_proxy(underlying).is_some() {
            return Err(MarketDataError::Unsupported {
                provider: THETADATA,
                what: QUOTE_CHAINS,
            });
        }
        let result = self.chain_at_inner(underlying, expiry, at).await;
        self.note_options(&result);
        result
    }

    /// The SPX close of `date`'s session (`Ok(None)` on a day that did not
    /// trade or has no row). Only the index itself: an XSP leg settles off
    /// its SPX proxy.
    async fn close_on(&self, underlying: &str, date: NaiveDate) -> Result<Option<f64>> {
        if underlying != "SPX" {
            return Ok(None);
        }
        Ok(self.eod_close(date).await?.and_then(|close| close.to_f64()))
    }
}
