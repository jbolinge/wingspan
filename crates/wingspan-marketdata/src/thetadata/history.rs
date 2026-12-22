//! Time travel through the Theta Terminal: the [`HistorySource`] half.
//!
//! The date/time bar asks "what was the market at `at`?". The terminal can
//! answer for any minute of its subscription's history, so the shape is the
//! live half's, with a date and a time of day on every request:
//!
//! * **A book's legs are asked for one contract at a time; a chain is one
//!   whole-expiry request.** `/option/at_time/quote` with `start_date =
//!   end_date = D` and `time_of_day = HH:MM:00.000` (New York), plus
//!   `strike` and `right` for a single contract. This is the opposite of
//!   the live half, and measured: on a real terminal a past day's whole
//!   expiry takes 4–9 s however few of its contracts are wanted, while one
//!   contract's quote takes ~50 ms and its greeks ~0.7 s — so a book of a
//!   dozen legs in five expiries was ten slow requests and is now two dozen
//!   quick ones. A group too large for that to pay
//!   ([`QUOTES_SINGLY_MAX`], [`GREEKS_SINGLY_MAX`]) still goes whole, and so
//!   does one whose whole expiry is already in the cache (the Model tab's
//!   chain fetched it).
//! * **Minute boundaries only**: the vendor warns a sub-minute time "may
//!   cause the request to hang", so an instant off the grid is floored to
//!   its minute.
//! * **Every answer is stamped `as_of = at`** — the quote *is* the market at
//!   that instant (the [`HistorySource`] rule). The row's own timestamp (the
//!   real quote time, at or before `at`) is not used.
//! * **The open is read a minute in.** At exactly 09:30:00 the index has
//!   not printed (a real terminal answers 472) and an option's "at or
//!   before" quote is its last one of the overnight session, stamped 09:25 —
//!   five minutes and one opening older than the first index print. So a
//!   request for 09:30 is answered from 09:31, spot and options alike
//!   ([`Minute::traded`]): one consistent moment instead of a 09:31 index
//!   against 09:25 quotes.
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

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Timelike, Utc};
use futures::future::join_all;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use wingspan_core::calendar::market_date;
use wingspan_core::contract::{
    index_proxy, is_index, settlement_for_root, OptionContract, Settlement,
};
use wingspan_core::market::{Health, OptionQuote, UnderlyingQuote};

use super::live::{GreeksByStrike, GreeksCall};
use super::wire::{ny_to_utc, utc_to_ny, ContractRows, ListContractRow, PriceRow, QuoteRow};
use super::{refused, Endpoint, HistoryKey, Leg, Query, ThetaData};
use crate::error::{MarketDataError, Result};
use crate::history::HistorySource;
use crate::provider::THETADATA;
use crate::source::ChainExpiry;

/// A book group (the wanted contracts of one `(root, expiry)`) of at most
/// this many contracts has its quotes asked for one contract at a time.
///
/// Measured on a real terminal (Options Standard, 2026-12-15): one
/// contract's `/option/at_time/quote` on a past day answers in ~50 ms; the
/// whole expiry takes 3.8–5.6 s (8.5–9.6 s on another run) whatever is
/// wanted from it. The break-even is near 80 contracts; this stays well
/// under it, because the single-contract figure is one measurement.
pub const QUOTES_SINGLY_MAX: usize = 40;

/// The same bound for the greeks (`greeks = "thetadata"` only): one
/// contract's `/option/history/greeks/first_order` took 665 ms against 3.9 s
/// for the whole expiry, so the break-even is about six contracts.
pub const GREEKS_SINGLY_MAX: usize = 6;

/// The regular session's first minute: the one whose prints are late.
const OPEN: NaiveTime = match NaiveTime::from_hms_opt(9, 30, 0) {
    Some(t) => t,
    None => NaiveTime::MIN,
};

/// One minute of one New York day — what a history request is asked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Minute {
    pub(super) date: NaiveDate,
    pub(super) time: NaiveTime,
}

impl Minute {
    /// `at` in New York time, floored to its minute.
    pub(super) fn of(at: DateTime<Utc>) -> Self {
        let ny = utc_to_ny(at);
        let time = NaiveTime::from_hms_opt(ny.hour(), ny.minute(), 0).unwrap_or(NaiveTime::MIN);
        Self {
            date: ny.date(),
            time,
        }
    }

    /// The minute a request for this one is answered from: itself, except
    /// the opening bell, which is read at 09:31 (see the module docs).
    pub(super) fn traded(self) -> Self {
        if self.time == OPEN {
            Self {
                date: self.date,
                time: self.time + Duration::minutes(1),
            }
        } else {
            self
        }
    }

    /// `2026-08-31 12:00 New York time`
    pub(super) fn said(self) -> String {
        format!(
            "{} {} New York time",
            self.date.format("%Y-%m-%d"),
            self.time.format("%H:%M")
        )
    }

    /// The instant this minute ends.
    fn ends(self) -> DateTime<Utc> {
        ny_to_utc(self.date.and_time(self.time)) + Duration::minutes(1)
    }
}

/// The requested contracts of one group, by normalized strike and right.
type Wanted = BTreeMap<Leg, Vec<OptionContract>>;

type QuoteEntries = Arc<Vec<ContractRows<QuoteRow>>>;

impl ThetaData {
    // ------------------------------------------------------------ errors

    pub(super) fn no_history(detail: String) -> MarketDataError {
        MarketDataError::NoHistory {
            provider: THETADATA,
            detail,
        }
    }

    /// A tier refusal (403; 471 in the vendor's documentation) in history is
    /// "not in your subscription" at that minute — on a real terminal it is
    /// what a date before the subscription's first one answers; every other
    /// error passes through. `symbol` is what was asked for (named only for
    /// an index).
    fn history_error(
        endpoint: Endpoint,
        symbol: &str,
        err: MarketDataError,
        when: Minute,
    ) -> MarketDataError {
        match err {
            err if refused(&err) => {
                let what = match endpoint {
                    Endpoint::IndexAtTimePrice | Endpoint::IndexHistoryEod => {
                        format!("{symbol} index history")
                    }
                    Endpoint::OptionHistoryGreeksFirstOrder | Endpoint::OptionHistoryGreeksAll => {
                        "option greeks history".to_string()
                    }
                    Endpoint::OptionListContractsQuote => "the option contract list".to_string(),
                    _ => "option quote history".to_string(),
                };
                Self::no_history(format!(
                    "your Theta Data subscription does not cover {what} at {} — the date may \
                     be before the subscription's first one",
                    when.said()
                ))
            }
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
    pub(super) fn is_settled(&self, when: Minute) -> bool {
        when.ends() <= self.clock().now()
    }

    pub(super) fn cached<T: std::any::Any + Send + Sync>(
        &self,
        key: &HistoryKey,
    ) -> Option<Arc<T>> {
        let hit = self.history_cache().get::<T>(key);
        hit
    }

    /// Keep `value`, which holds `rows` rows (contracts, prints,
    /// expirations): the cache is bounded by rows as well as entries.
    pub(super) fn remember<T: std::any::Any + Send + Sync>(
        &self,
        key: HistoryKey,
        value: Arc<T>,
        rows: usize,
    ) {
        self.history_cache().put(key, value, rows);
    }

    // ------------------------------------------------------------ groups

    /// Whether a history request can quote `contract` at `date`: a root of
    /// its underlying, not yet expired, and not an AM contract on its own expiry date (no data that day).
    fn quotable_on(contract: &OptionContract, date: NaiveDate) -> bool {
        if contract.expiry < date {
            return false;
        }
        match settlement_for_root(&contract.underlying, &contract.root) {
            None => false,
            Some(Settlement::Am) => contract.expiry != date,
            Some(Settlement::Pm) => true,
        }
    }

    /// Whether the whole-expiry answer of `endpoint` for this group and
    /// minute is already in the cache (asking for it then costs nothing).
    fn has_whole(&self, endpoint: Endpoint, root: &str, expiry: NaiveDate, when: Minute) -> bool {
        let key: HistoryKey = (
            endpoint,
            root.to_string(),
            Some(expiry),
            None,
            when.date,
            when.time,
        );
        self.history_cache().contains(&key)
    }

    /// One `(root, expiry)` at one minute: the NBBO of the whole expiry, or
    /// of `only` one contract of it. Kept per minute once the minute is
    /// over; an empty answer is not kept.
    async fn at_time_entries(
        &self,
        root: &str,
        expiry: NaiveDate,
        only: Option<Leg>,
        when: Minute,
    ) -> Result<QuoteEntries> {
        let key: HistoryKey = (
            Endpoint::OptionAtTimeQuote,
            root.to_string(),
            Some(expiry),
            only,
            when.date,
            when.time,
        );
        if let Some(hit) = self.cached::<Vec<ContractRows<QuoteRow>>>(&key) {
            return Ok(hit);
        }
        let query = Query::new().symbol(root).expiration(expiry);
        let query = match only {
            Some((strike, right)) => query.strike(strike).right(right),
            None => query,
        };
        let mut entries = self
            .contract_rows::<QuoteRow>(
                Endpoint::OptionAtTimeQuote,
                query
                    .date("start_date", when.date)
                    .date("end_date", when.date)
                    .time("time_of_day", when.time),
            )
            .await
            .map_err(|err| Self::history_error(Endpoint::OptionAtTimeQuote, root, err, when))?;
        if let Some(leg) = only {
            // Whatever else an answer holds, it answers for the one contract
            // that was asked: N single answers must not each quote the book.
            entries.retain(|e| Self::entry_in(e, root, expiry) && Self::leg_of(e) == leg);
        }
        let entries = Arc::new(entries);
        if !entries.is_empty() && self.is_settled(when) {
            self.remember(key, entries.clone(), entries.len());
        }
        Ok(entries)
    }

    /// Theta Data's greeks for one group — or `only` one contract of it —
    /// at one minute (`thetadata` mode only; `computed` asks nothing). Kept
    /// per minute like the quotes, but only a non-empty answer.
    async fn greeks_at(
        &self,
        root: &str,
        expiry: NaiveDate,
        only: Option<Leg>,
        when: Minute,
    ) -> GreeksByStrike {
        let key: HistoryKey = (
            Endpoint::OptionHistoryGreeksFirstOrder,
            root.to_string(),
            Some(expiry),
            only,
            when.date,
            when.time,
        );
        if let Some(hit) = self.cached::<GreeksByStrike>(&key) {
            return (*hit).clone();
        }
        let mut greeks = self
            .greeks_for(
                GreeksCall::History {
                    date: when.date,
                    at: when.time,
                },
                root,
                expiry,
                only,
            )
            .await;
        if let Some(leg) = only {
            greeks.retain(|key, _| *key == leg);
        }
        if !greeks.is_empty() && self.is_settled(when) {
            self.remember(key, Arc::new(greeks.clone()), greeks.len());
        }
        greeks
    }

    /// One whole group, quotes and greeks together, as `(entries, greeks)`,
    /// read at the minute `when` is answered from ([`Minute::traded`]). What
    /// a chain is built from.
    async fn group_at(
        &self,
        root: &str,
        expiry: NaiveDate,
        when: Minute,
    ) -> Result<(QuoteEntries, GreeksByStrike)> {
        let when = when.traded();
        let quotes = self.at_time_entries(root, expiry, None, when);
        let greeks = self.greeks_at(root, expiry, None, when);
        let (quotes, greeks) = futures::join!(quotes, greeks);
        Ok((quotes?, greeks))
    }

    fn entry_in(entry: &ContractRows<QuoteRow>, root: &str, expiry: NaiveDate) -> bool {
        entry.contract.symbol == root && entry.contract.expiration == expiry
    }

    fn leg_of(entry: &ContractRows<QuoteRow>) -> Leg {
        (entry.contract.strike.normalize(), entry.contract.right)
    }

    /// The quotes of the `wanted` contracts of one group at `when`: one
    /// request per contract, or — for a group too large for that to pay, or
    /// one whose whole expiry is already cached — the whole expiry.
    async fn wanted_entries(
        &self,
        root: &str,
        expiry: NaiveDate,
        wanted: &Wanted,
        when: Minute,
    ) -> Result<Vec<QuoteEntries>> {
        if wanted.len() > QUOTES_SINGLY_MAX
            || self.has_whole(Endpoint::OptionAtTimeQuote, root, expiry, when)
        {
            return Ok(vec![self.at_time_entries(root, expiry, None, when).await?]);
        }
        join_all(
            wanted
                .keys()
                .map(|leg| self.at_time_entries(root, expiry, Some(*leg), when)),
        )
        .await
        .into_iter()
        .collect()
    }

    /// Theta Data's greeks of the `wanted` contracts of one group at `when`,
    /// by the same rule as [`ThetaData::wanted_entries`] with its own bound.
    /// `computed` mode asks nothing either way.
    async fn wanted_greeks(
        &self,
        root: &str,
        expiry: NaiveDate,
        wanted: &Wanted,
        when: Minute,
    ) -> GreeksByStrike {
        if wanted.len() > GREEKS_SINGLY_MAX
            || self.has_whole(Endpoint::OptionHistoryGreeksFirstOrder, root, expiry, when)
        {
            return self.greeks_at(root, expiry, None, when).await;
        }
        join_all(
            wanted
                .keys()
                .map(|leg| self.greeks_at(root, expiry, Some(*leg), when)),
        )
        .await
        .into_iter()
        .flatten()
        .collect()
    }

    async fn quote_group_at(
        &self,
        root: &str,
        expiry: NaiveDate,
        wanted: &Wanted,
        parity_only: &BTreeSet<OptionContract>,
        when: Minute,
        at: DateTime<Utc>,
    ) -> Result<Vec<OptionQuote>> {
        let when = when.traded();
        // Calibration candidates would push a small group over the greeks
        // bound, for greeks nobody is shown.
        let mut shown = wanted.clone();
        shown.retain(|_, contracts| contracts.iter().any(|c| !parity_only.contains(c)));
        let (answers, greeks) = futures::join!(
            self.wanted_entries(root, expiry, wanted, when),
            self.wanted_greeks(root, expiry, &shown, when)
        );
        let answers = answers?;
        let mut out = Vec::new();
        for entry in answers
            .iter()
            .flat_map(|entries| entries.iter())
            .filter(|e| Self::entry_in(e, root, expiry))
        {
            let key = Self::leg_of(entry);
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
        parity_only: &BTreeSet<OptionContract>,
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
            // Nothing the terminal could be asked about (all expired):
            // not quoted, which the chain reports as missing quotes.
            return Ok(Vec::new());
        }
        let answers = join_all(groups.iter().map(|((root, expiry), wanted)| {
            self.quote_group_at(root, *expiry, wanted, parity_only, when, at)
        }))
        .await;
        let mut out = Vec::with_capacity(contracts.len());
        // As in the live half: a failed XSP group beside others costs only
        // its own quotes, which the SPXW proxy stands in for.
        let main = Self::has_main_contract(groups.values());
        for (((root, expiry), _), answer) in groups.iter().zip(answers) {
            match answer {
                Ok(quotes) => out.extend(quotes),
                Err(err) if main && index_proxy(root).is_some() => {
                    tracing::debug!(%err, root, %expiry, "thetadata quotes failed; the proxy stands in");
                }
                Err(err) => return Err(err),
            }
        }
        if !out.iter().any(|q| !main || !q.contract.is_proxied()) {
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
            .map_err(|err| {
                Self::history_error(Endpoint::IndexAtTimePrice, underlying, err, when)
            })?;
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

    async fn index_level_at(&self, underlying: &str, at: DateTime<Utc>) -> Result<Decimal> {
        let when = Minute::of(at);
        // The first print lands just after the bell: 09:30 is read at 09:31.
        Self::positive_price(&self.price_rows(underlying, when.traded()).await?).ok_or_else(|| {
            Self::no_history(format!("no {underlying} index level at {}", when.said()))
        })
    }

    async fn spot_at_inner(&self, underlying: &str, at: DateTime<Utc>) -> Result<UnderlyingQuote> {
        let last = if is_index(underlying) {
            self.index_level_at(underlying, at).await?
        } else {
            self.stock_price_at(underlying, at).await?
        };
        Ok(UnderlyingQuote {
            symbol: underlying.to_string(),
            last,
            change: self.day_change(underlying, last, at).await,
            as_of: at,
        })
    }

    // ------------------------------------------------------- expirations

    /// `/option/list/contracts/quote` for the roots of `underlying`: all in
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
            None,
            date,
            NaiveTime::MIN,
        );
        if let Some(hit) = self.cached::<Vec<ChainExpiry>>(&key) {
            return Ok((*hit).clone());
        }
        let roots = Self::underlying_roots(underlying);
        let rows = self.listed_contracts(&roots, date).await.map_err(|err| {
            Self::history_error(Endpoint::OptionListContractsQuote, underlying, err, when)
        })?;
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
        self.status().history_health()
    }

    async fn spot_at(&self, underlying: &str, at: DateTime<Utc>) -> Result<UnderlyingQuote> {
        let result = self.spot_at_inner(underlying, at).await;
        match &result {
            Err(err) if err.is_no_history() => {}
            // XSP's own level is an extra: SPX ÷ 10 stands in for it.
            _ if index_proxy(underlying).is_some() => {}
            other => self.record_spot(other.as_ref().map(|_| ())),
        }
        result
    }

    async fn quotes_at(
        &self,
        contracts: &[OptionContract],
        at: DateTime<Utc>,
    ) -> Result<Vec<OptionQuote>> {
        self.quotes_at_for(contracts, &BTreeSet::new(), at).await
    }

    async fn quotes_at_for(
        &self,
        contracts: &[OptionContract],
        parity_only: &BTreeSet<OptionContract>,
        at: DateTime<Utc>,
    ) -> Result<Vec<OptionQuote>> {
        if contracts.is_empty() {
            return Ok(Vec::new());
        }
        let result = self.quotes_at_inner(contracts, parity_only, at).await;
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
        let result = self.chain_at_inner(underlying, expiry, at).await;
        self.note_options(&result);
        result
    }

    /// The close of `date`'s session (`Ok(None)` on a day that did not trade
    /// or has no row), of any underlying: the index report's or the stock's.
    async fn close_on(&self, underlying: &str, date: NaiveDate) -> Result<Option<f64>> {
        Ok(self
            .eod_close(underlying, date)
            .await?
            .and_then(|close| close.to_f64()))
    }
}
