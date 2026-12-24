//! The live half: spot, the book's quotes, the chain, and greeks.
//!
//! The rule that shapes all of it: **one request per `(root, expiry)`**. A
//! whole-expiry snapshot answers every strike of an expiry at once, so the
//! book costs as many requests as it has expiries, the chain costs one, and
//! the greeks (when asked for at all) ride beside them one per group. The
//! groups run in parallel, bounded by the client's semaphore.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use chrono::{DateTime, Datelike, NaiveDate, NaiveTime, Utc, Weekday};
use futures::future::join_all;
use rust_decimal::Decimal;
use wingspan_core::calendar::{is_trading_day, market_date, previous_trading_day};
use wingspan_core::contract::{
    has_single_pm_root, index_proxy, is_index, settlement_for_root, weekly_root, OptionContract,
    Right, Settlement,
};
use wingspan_core::market::{GreeksHint, Health, OptionQuote, UnderlyingQuote};

use super::stock::stock_symbol;
use super::wire::{
    ny_to_utc, utc_to_ny, ContractRows, EodRow, ExpirationRow, GreeksRow, OhlcRow, OpenInterestRow,
    PriceRow, QuoteRow,
};
use super::{
    lock, refused, CachedOpenInterest, Endpoint, GreeksMode, GreeksTier, Leg, OpenInterest, Query,
    ThetaData, IV_ERROR_MAX, VEGA_DIVISOR,
};
use crate::error::{MarketDataError, Result};
use crate::provider::THETADATA;
use crate::source::{mark_of, ChainExpiry, DayRange, ExpiryKind, OptionQuoteSource, SpotSource};

/// When the vendor generates a session's end-of-day report, New
/// York time (RESEARCH §5). Before it, today's "close" — if the terminal
/// answers at all — is not the close.
fn eod_report_time() -> NaiveTime {
    NaiveTime::from_hms_opt(17, 15, 0).unwrap_or(NaiveTime::MIN)
}

/// The open-interest report lands at ~06:30 New York (RESEARCH §5, a
/// `06:30:13` stamp). An answer older than today fetched before this is
/// asked again once after it, instead of standing for the whole day.
fn open_interest_settled_time() -> NaiveTime {
    NaiveTime::from_hms_opt(6, 45, 0).unwrap_or(NaiveTime::MIN)
}

/// Which greeks endpoints a [`ThetaData::greeks_for`] call reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // `History` is the history half's
pub(crate) enum GreeksCall {
    /// `/option/snapshot/greeks/*`, the latest row per contract.
    Snapshot,
    /// `/option/history/greeks/*` on `date`, the row at `at` (New York wall
    /// time, on the minute) or the last one before it.
    History { date: NaiveDate, at: NaiveTime },
}

/// Greeks hints of one `(root, expiry)`, by normalized strike and right.
pub(crate) type GreeksByStrike = BTreeMap<(Decimal, Right), GreeksHint>;

/// The requested contracts of one group, by normalized strike and right.
type Wanted = BTreeMap<(Decimal, Right), Vec<OptionContract>>;

impl ThetaData {
    // --------------------------------------------------------- row rules

    /// One NBBO row as a quote of `contract`. A negative side is no side;
    /// `0 x 0` is no market at all (both `None`); `0 x ask` is a real bid of
    /// zero. `mark` is the mid; `last`, volume, open interest and both hints
    /// are left for the caller.
    pub(crate) fn quote_from_row(
        contract: &OptionContract,
        row: &QuoteRow,
        as_of: DateTime<Utc>,
    ) -> OptionQuote {
        let side = |v: Option<Decimal>| v.filter(|d| *d >= Decimal::ZERO);
        let (bid, ask) = match (side(row.bid), side(row.ask)) {
            (Some(b), Some(a)) if b.is_zero() && a.is_zero() => (None, None),
            other => other,
        };
        OptionQuote {
            contract: contract.clone(),
            bid,
            ask,
            last: None,
            mark: mark_of(bid, ask, None),
            iv_hint: None,
            greeks_hint: None,
            as_of,
            volume: None,
            open_interest: None,
        }
    }

    /// One greeks row as a hint in Wingspan's units, or `None` when the row
    /// is unusable: no (finite, positive) `implied_vol`, or `|iv_error| >=`
    /// [`IV_ERROR_MAX`] — Theta Data's failed solve is a 200 row with
    /// `iv_error` 100. Vega is divided by [`VEGA_DIVISOR`]; delta, gamma and
    /// theta pass through (per index point, per calendar day). `gamma` only
    /// when the row came from a `/greeks/all` endpoint.
    pub(crate) fn hint_from_greeks(row: &GreeksRow, gamma: bool) -> Option<GreeksHint> {
        let iv = row.implied_vol.filter(|v| v.is_finite())?;
        if iv <= 0.0 {
            return None;
        }
        if let Some(err) = row.iv_error {
            if !err.is_finite() || err.abs() >= IV_ERROR_MAX {
                return None;
            }
        }
        let finite = |v: Option<f64>| v.filter(|x| x.is_finite());
        let hint = GreeksHint {
            delta: finite(row.delta),
            gamma: if gamma { finite(row.gamma) } else { None },
            theta: finite(row.theta),
            vega: finite(row.vega).map(|v| v / VEGA_DIVISOR),
        };
        (hint.delta.is_some()
            || hint.gamma.is_some()
            || hint.theta.is_some()
            || hint.vega.is_some())
        .then_some(hint)
    }

    /// How the exchange schedules `expiry` of `root`. Theta Data has no
    /// expiration-type field, so this is the fixture's and tastytrade's
    /// classification: the AM root is the monthly; the weekly root is a
    /// `weekly` on a Friday (a third-Friday SPXW included) and a `daily`
    /// Monday to Thursday; anything else `unknown` rather than a guess. An
    /// underlying with one root (XSP, a stock) has no root to tell its
    /// monthlies by, so there the date does
    /// ([`ExpiryKind::of_single_root`]).
    pub(crate) fn expiry_kind(underlying: &str, root: &str, expiry: NaiveDate) -> ExpiryKind {
        if root == underlying && has_single_pm_root(underlying) {
            return ExpiryKind::of_single_root(expiry);
        }
        match settlement_for_root(underlying, root) {
            Some(Settlement::Am) if root == underlying => ExpiryKind::Monthly,
            Some(Settlement::Pm) if root == weekly_root(underlying) && root != underlying => {
                match expiry.weekday() {
                    Weekday::Fri => ExpiryKind::Weekly,
                    Weekday::Sat | Weekday::Sun => ExpiryKind::Unknown,
                    _ => ExpiryKind::Daily,
                }
            }
            _ => ExpiryKind::Unknown,
        }
    }

    /// The last data row of an entry whose timestamp parses, with that
    /// timestamp as an instant. A row with no readable timestamp is dropped:
    /// a live quote without an `as_of` would be a quote of unknown age.
    fn latest_timed<T>(
        rows: &[T],
        ts: impl Fn(&T) -> Option<chrono::NaiveDateTime>,
    ) -> Option<(&T, DateTime<Utc>)> {
        rows.iter()
            .filter_map(|row| ts(row).map(|t| (row, t)))
            .max_by_key(|(_, t)| *t)
            .map(|(row, t)| (row, ny_to_utc(t)))
    }

    fn in_group<T>(entry: &ContractRows<T>, root: &str, expiry: NaiveDate) -> bool {
        entry.contract.symbol == root && entry.contract.expiration == expiry
    }

    // -------------------------------------------------------------- EOD

    /// The close of `underlying` in `date`'s session, from the end-of-day
    /// report of its kind (`/index/history/eod`, `/stock/history/eod`). A
    /// non-trading day is `Ok(None)` with no request; no row (or a close that
    /// is not positive) is `Ok(None)`. Kept per symbol and date forever once
    /// known — the past does not change; errors and `None` are not kept.
    ///
    /// A session that has not had its report yet — a future date, or today
    /// before 17:15 New York — is `Ok(None)` with **no request**: whatever
    /// the terminal might answer then (KU #10) is at best provisional, and
    /// cached forever it would settle today's expiring legs, and measure
    /// tomorrow's day change, against an intraday level.
    pub(crate) async fn eod_close(
        &self,
        underlying: &str,
        date: NaiveDate,
    ) -> Result<Option<Decimal>> {
        if !is_trading_day(date) {
            return Ok(None);
        }
        let now = self.clock.now();
        let today = market_date(now);
        if date > today || (date == today && utc_to_ny(now).time() < eod_report_time()) {
            return Ok(None);
        }
        let key = (underlying.to_string(), date);
        if let Some(close) = lock(&self.eod).get(&key) {
            return Ok(Some(*close));
        }
        let (endpoint, symbol) = if is_index(underlying) {
            (Endpoint::IndexHistoryEod, underlying.to_string())
        } else {
            (Endpoint::StockHistoryEod, stock_symbol(underlying))
        };
        // One row, wanted by a live refresh as much as by time travel: the
        // short timeout for both kinds, whatever `is_history` says.
        let rows: Vec<EodRow> = self
            .rows_within(
                endpoint,
                Query::new()
                    .symbol(&symbol)
                    .date("start_date", date)
                    .date("end_date", date),
                self.config.snapshot_timeout,
            )
            .await?;
        // The report has no date column; when a row says which day it is
        // about it must be `date`, and one that does not say is taken.
        let close = rows
            .iter()
            .find(|row| row.date() == Some(date))
            .or_else(|| rows.iter().find(|row| row.date().is_none()))
            .and_then(|row| row.close)
            .filter(|close| *close > Decimal::ZERO);
        if let Some(close) = close {
            lock(&self.eod).insert(key, close);
        }
        Ok(close)
    }

    /// `last` against the close of the session before `as_of`'s; best-effort.
    pub(super) async fn day_change(
        &self,
        underlying: &str,
        last: Decimal,
        as_of: DateTime<Utc>,
    ) -> Option<Decimal> {
        let previous = previous_trading_day(market_date(as_of));
        match self.eod_close(underlying, previous).await {
            Ok(close) => close.map(|close| last - close),
            Err(err) => {
                tracing::debug!(%err, underlying, %previous, "thetadata prior close failed");
                None
            }
        }
    }

    // ----------------------------------------------------------- greeks

    /// Theta Data's greeks for one `(root, expiry)`, in Wingspan's units.
    ///
    /// `computed` mode → an empty map and **no request**. Otherwise the
    /// sticky tier decides: unknown or `all` → ask `/greeks/all` first (a
    /// refusal — 403, or the documented 471 — is the expected answer on
    /// Options Standard: remember
    /// `first_order` for the life of the client — not an error); then
    /// `/greeks/first_order`, whose own refusal means no greeks subscription at
    /// all (`unavailable`, never asked again). Any other failure (timeout,
    /// 5xx, decode) sets the greeks error and returns nothing, to be retried
    /// next call; a success clears it. Never fails the caller: the quotes are
    /// served without hints.
    ///
    /// **History never touches the sticky tier.** A history refusal may only
    /// mean the date is before the subscription's first one (RESEARCH
    /// §8.11), and a time-travel step must not take live gamma away over
    /// that. What history may learn is its own, smaller thing: while the live
    /// tier is still unknown, a `/greeks/all` refusal followed by
    /// `/greeks/first_order` answering *with rows for the same request*
    /// proves the date is covered and `/all` is not ours, so later history
    /// requests skip `/all` (`history_first_order`) — until a live answer
    /// says otherwise. Without it a client that travelled before its first
    /// live greeks would spend a refused `/all` on every request of every
    /// step.
    ///
    /// `only` narrows the request to one contract of the expiry (the history
    /// half asks a book's legs one by one); `None` is the whole expiry.
    ///
    /// While the tier is being learnt the requests take turns (one refused
    /// `/all` between them, not one each). If the turn before this one failed
    /// outright (timeout, 5xx), the waiting ones do not each repeat it —
    /// that would stall the book's quotes by one timeout per expiry — they
    /// go without greeks this call, and the next refresh asks again.
    pub(crate) async fn greeks_for(
        &self,
        call: GreeksCall,
        root: &str,
        expiry: NaiveDate,
        only: Option<Leg>,
    ) -> GreeksByStrike {
        if self.config.greeks == GreeksMode::Computed {
            return GreeksByStrike::new();
        }
        let (all, first_order) = match call {
            GreeksCall::Snapshot => (
                Endpoint::OptionSnapshotGreeksAll,
                Endpoint::OptionSnapshotGreeksFirstOrder,
            ),
            GreeksCall::History { .. } => (
                Endpoint::OptionHistoryGreeksAll,
                Endpoint::OptionHistoryGreeksFirstOrder,
            ),
        };
        let live = matches!(call, GreeksCall::Snapshot);
        // Which endpoint this call starts at, from what is known so far.
        let known = || match self.greeks_tier() {
            Some(GreeksTier::Unavailable) => Some(None),
            Some(GreeksTier::FirstOrder) => Some(Some(first_order)),
            Some(GreeksTier::All) => Some(Some(all)),
            None if !live && self.history_first_order.load(Ordering::SeqCst) => {
                Some(Some(first_order))
            }
            None => None,
        };
        let mut start = known();
        // Learning the tier: one request at a time, so concurrent requests
        // spend a single refused `/all` between them.
        let failures_before = self.tier_failures.load(Ordering::SeqCst);
        let gate = if start.is_none() {
            let gate = self.tier_gate.lock().await;
            if self.tier_failures.load(Ordering::SeqCst) != failures_before {
                // The request ahead of us asked `/all` while we waited and it
                // failed outright; asking again now would only wait it out
                // again.
                return GreeksByStrike::new();
            }
            start = known();
            Some(gate)
        } else {
            None
        };
        match start {
            Some(None) => return GreeksByStrike::new(),
            Some(Some(endpoint)) if endpoint == first_order => {
                drop(gate);
                return self
                    .greeks_first_order(first_order, call, root, expiry, only, false)
                    .await;
            }
            _ => {}
        }
        let answer = self
            .contract_rows::<GreeksRow>(all, Self::greeks_query(call, root, expiry, only))
            .await;
        match answer {
            Ok(entries) => {
                // An empty answer proves nothing about the tier.
                let tier = (live && !entries.is_empty()).then_some(GreeksTier::All);
                self.record_greeks(tier, None);
                Self::greeks_map(&entries, call, root, expiry, true)
            }
            Err(err) if refused(&err) && live => {
                // Live, not an error: the subscription is Options Standard.
                // The first-order answer records its own outcome.
                self.record_greeks(Some(GreeksTier::FirstOrder), None);
                drop(gate);
                self.greeks_first_order(first_order, call, root, expiry, only, false)
                    .await
            }
            Err(err) if refused(&err) => {
                // In history it says only that this date's `/all` is not
                // ours, so first_order answers this call and the live tier
                // stays. The turn is kept until it has answered: if it
                // proves `/all` is simply not in the subscription, the
                // requests waiting behind this one go straight to
                // first_order instead of each spending a refused `/all`.
                let greeks = self
                    .greeks_first_order(first_order, call, root, expiry, only, true)
                    .await;
                drop(gate);
                greeks
            }
            Err(err) => {
                tracing::debug!(%err, "thetadata greeks (all) failed");
                self.tier_failures.fetch_add(1, Ordering::SeqCst);
                self.record_greeks(None, Some(err.to_string()));
                GreeksByStrike::new()
            }
        }
    }

    /// `all_refused`: this request's `/greeks/all` was just refused, so rows
    /// here prove that history can skip `/all` (see
    /// [`ThetaData::greeks_for`]).
    async fn greeks_first_order(
        &self,
        endpoint: Endpoint,
        call: GreeksCall,
        root: &str,
        expiry: NaiveDate,
        only: Option<Leg>,
        all_refused: bool,
    ) -> GreeksByStrike {
        match self
            .contract_rows::<GreeksRow>(endpoint, Self::greeks_query(call, root, expiry, only))
            .await
        {
            Ok(entries) => {
                let learn = matches!(call, GreeksCall::Snapshot);
                if all_refused && !learn && !entries.is_empty() {
                    self.history_first_order.store(true, Ordering::SeqCst);
                }
                self.record_greeks(
                    (learn && !entries.is_empty()).then_some(GreeksTier::FirstOrder),
                    None,
                );
                Self::greeks_map(&entries, call, root, expiry, false)
            }
            Err(err) if refused(&err) => {
                // On the live path this is the subscription: never ask
                // again. In history it may only mean the date is before the
                // subscription's first one (RESEARCH §8.11), so the live
                // greeks are not given up over it.
                let tier = matches!(call, GreeksCall::Snapshot).then_some(GreeksTier::Unavailable);
                self.record_greeks(tier, Some(err.to_string()));
                GreeksByStrike::new()
            }
            Err(err) => {
                tracing::debug!(%err, "thetadata greeks (first order) failed");
                self.record_greeks(None, Some(err.to_string()));
                GreeksByStrike::new()
            }
        }
    }

    fn greeks_query(call: GreeksCall, root: &str, expiry: NaiveDate, only: Option<Leg>) -> Query {
        let query = Query::new().symbol(root).expiration(expiry);
        let query = match only {
            Some((strike, right)) => query.strike(strike).right(right),
            None => query,
        };
        match call {
            GreeksCall::Snapshot => query,
            GreeksCall::History { date, at } => query
                .date("date", date)
                .param("interval", "1m")
                .time("start_time", at)
                .time("end_time", at),
        }
    }

    fn greeks_map(
        entries: &[ContractRows<GreeksRow>],
        call: GreeksCall,
        root: &str,
        expiry: NaiveDate,
        gamma: bool,
    ) -> GreeksByStrike {
        let mut out = GreeksByStrike::new();
        for entry in entries.iter().filter(|e| Self::in_group(e, root, expiry)) {
            let row = match call {
                GreeksCall::Snapshot => entry.data.last(),
                GreeksCall::History { date, at } => {
                    let target = date.and_time(at);
                    let timed = entry
                        .data
                        .iter()
                        .filter_map(|r| r.timestamp.map(|t| (r, t)))
                        .filter(|(_, t)| *t <= target)
                        .max_by_key(|(_, t)| *t)
                        .map(|(r, _)| r);
                    // No row says when it is from: take the last one.
                    if entry.data.iter().all(|r| r.timestamp.is_none()) {
                        entry.data.last()
                    } else {
                        timed
                    }
                }
            };
            if let Some(hint) = row.and_then(|r| Self::hint_from_greeks(r, gamma)) {
                out.insert(
                    (entry.contract.strike.normalize(), entry.contract.right),
                    hint,
                );
            }
        }
        out
    }

    // ----------------------------------------------------------- quotes

    /// Whether the provider can quote `contract` live today: a root of its
    /// underlying, not expired, and not an AM contract on its own expiry date (no data that
    /// day, per the vendor).
    fn quotable(contract: &OptionContract, today: NaiveDate) -> bool {
        if contract.expiry < today {
            return false;
        }
        match settlement_for_root(&contract.underlying, &contract.root) {
            None => false,
            Some(Settlement::Am) => contract.expiry != today,
            Some(Settlement::Pm) => true,
        }
    }

    /// One group's quotes: one whole-expiry snapshot, filtered to `wanted`,
    /// plus the greeks in `thetadata` mode — unless every contract wanted is
    /// `parity_only`, whose greeks nobody reads.
    async fn quote_group(
        &self,
        root: &str,
        expiry: NaiveDate,
        wanted: &Wanted,
        parity_only: &BTreeSet<OptionContract>,
    ) -> Result<Vec<OptionQuote>> {
        let shown = wanted.values().flatten().any(|c| !parity_only.contains(c));
        let quotes = self.contract_rows::<QuoteRow>(
            Endpoint::OptionSnapshotQuote,
            Query::new().symbol(root).expiration(expiry),
        );
        let greeks = async {
            if shown {
                self.greeks_for(GreeksCall::Snapshot, root, expiry, None)
                    .await
            } else {
                GreeksByStrike::new()
            }
        };
        let (entries, greeks) = futures::join!(quotes, greeks);
        let entries = entries?;
        let mut out = Vec::new();
        for entry in entries.iter().filter(|e| Self::in_group(e, root, expiry)) {
            let key = (entry.contract.strike.normalize(), entry.contract.right);
            let Some(contracts) = wanted.get(&key) else {
                continue;
            };
            let Some((row, as_of)) = Self::latest_timed(&entry.data, |r| r.timestamp) else {
                continue;
            };
            for contract in contracts {
                let mut quote = Self::quote_from_row(contract, row, as_of);
                quote.greeks_hint = greeks.get(&key).copied();
                out.push(quote);
            }
        }
        Ok(out)
    }

    async fn quotes_inner(
        &self,
        contracts: &[OptionContract],
        parity_only: &BTreeSet<OptionContract>,
    ) -> Result<Vec<OptionQuote>> {
        let today = market_date(self.clock.now());
        let mut groups: BTreeMap<(String, NaiveDate), Wanted> = BTreeMap::new();
        for contract in contracts.iter().filter(|c| Self::quotable(c, today)) {
            let same = groups
                .entry((contract.root.clone(), contract.expiry))
                .or_default()
                .entry((contract.strike.normalize(), contract.right))
                .or_default();
            if !same.contains(contract) {
                same.push(contract.clone());
            }
        }
        let answers =
            join_all(groups.iter().map(|((root, expiry), wanted)| {
                self.quote_group(root, *expiry, wanted, parity_only)
            }))
            .await;
        // XSP can always be priced off its SPXW proxy, so inside a request
        // for something else its failure costs only its own quotes.
        let main = Self::has_main_contract(groups.values());
        let mut out = Vec::with_capacity(contracts.len());
        for (((root, expiry), _), answer) in groups.iter().zip(answers) {
            match answer {
                Ok(quotes) => out.extend(quotes),
                Err(err) if main && index_proxy(root).is_some() => {
                    tracing::debug!(%err, root, %expiry, "thetadata quotes failed; the proxy stands in");
                }
                // Any other group that failed outright fails the call: a
                // half-priced book is worse than the next rung's whole one.
                Err(err) => return Err(err),
            }
        }
        let judged: Vec<&OptionQuote> = out
            .iter()
            .filter(|q| !main || !q.contract.is_proxied())
            .collect();
        if judged.is_empty() {
            return Err(MarketDataError::NoData {
                provider: THETADATA,
                detail: format!("any of the {} requested contracts", contracts.len()),
            });
        }
        if !Self::any_market(judged) {
            // Every quote is `0 x 0` — OPRA's premarket zeros, most likely
            // (RESEARCH §5). Published, that is a book with no marks while a
            // working rung below goes unasked: fall through instead, as the
            // history half re-asks a 09:30 all-zero answer.
            return Err(MarketDataError::NoData {
                provider: THETADATA,
                detail: format!(
                    "a market in any of the {} requested contracts (every quote is 0 x 0)",
                    contracts.len()
                ),
            });
        }
        Ok(out)
    }

    /// Whether the request holds a contract that has no proxy to fall back
    /// on — what decides if a failed XSP group may be passed over.
    pub(super) fn has_main_contract<'a>(
        groups: impl IntoIterator<Item = &'a BTreeMap<Leg, Vec<OptionContract>>>,
    ) -> bool {
        groups
            .into_iter()
            .flat_map(BTreeMap::values)
            .flatten()
            .any(|c| !c.is_proxied())
    }

    /// Whether any quote has a bid or an ask (`0 x 0` is neither).
    fn any_market<'a>(quotes: impl IntoIterator<Item = &'a OptionQuote>) -> bool {
        quotes
            .into_iter()
            .any(|q| q.bid.is_some() || q.ask.is_some())
    }

    // ------------------------------------------------------------ chain

    /// Open interest of one `(root, expiry)`: reported once a day (~06:30
    /// ET, the previous day's), so kept per market day. Best-effort.
    ///
    /// The market day rolls at New York midnight, hours before the report:
    /// an answer fetched before ~06:45 whose rows are not stamped today is
    /// yesterday's report, so it is kept only until then and asked once
    /// more after it — not served all day as today's.
    async fn open_interest_for(&self, root: &str, expiry: NaiveDate) -> Option<OpenInterest> {
        let now = self.clock.now();
        let today = market_date(now);
        let key = (root.to_string(), expiry);
        if let Some(cached) = lock(&self.open_interest).get(&key) {
            if cached.day == today && cached.until.is_none_or(|until| now < until) {
                return Some(cached.oi.clone());
            }
        }
        let entries = match self
            .contract_rows::<OpenInterestRow>(
                Endpoint::OptionSnapshotOpenInterest,
                Query::new().symbol(root).expiration(expiry),
            )
            .await
        {
            Ok(entries) => entries,
            Err(err) => {
                tracing::debug!(%err, root, %expiry, "thetadata open interest failed");
                return None;
            }
        };
        let in_group = || entries.iter().filter(|e| Self::in_group(e, root, expiry));
        let map: BTreeMap<(Decimal, Right), u64> = in_group()
            .filter_map(|e| {
                let oi = e.data.iter().rev().find_map(|r| r.open_interest)?;
                Some(((e.contract.strike.normalize(), e.contract.right), oi))
            })
            .collect();
        if map.is_empty() {
            return None;
        }
        let reported = in_group()
            .flat_map(|e| e.data.iter().filter_map(|r| r.timestamp))
            .max()
            .map(|t| t.date());
        let settled_at = today.and_time(open_interest_settled_time());
        let until =
            (reported != Some(today) && utc_to_ny(now) < settled_at).then(|| ny_to_utc(settled_at));
        let map = std::sync::Arc::new(map);
        lock(&self.open_interest).insert(
            key,
            CachedOpenInterest {
                day: today,
                until,
                oi: map.clone(),
            },
        );
        Some(map)
    }

    /// Volume and the day's last trade of one `(root, expiry)`. Best-effort.
    async fn volume_for(
        &self,
        root: &str,
        expiry: NaiveDate,
    ) -> BTreeMap<(Decimal, Right), (Option<u64>, Option<Decimal>)> {
        match self
            .contract_rows::<OhlcRow>(
                Endpoint::OptionSnapshotOhlc,
                Query::new().symbol(root).expiration(expiry),
            )
            .await
        {
            Ok(entries) => entries
                .iter()
                .filter(|e| Self::in_group(e, root, expiry))
                .filter_map(|e| {
                    let row = e.data.last()?;
                    Some((
                        (e.contract.strike.normalize(), e.contract.right),
                        (row.volume, row.close),
                    ))
                })
                .collect(),
            Err(err) => {
                tracing::debug!(%err, root, %expiry, "thetadata volume failed");
                BTreeMap::new()
            }
        }
    }

    async fn chain_inner(
        &self,
        underlying: &str,
        expiry: &ChainExpiry,
    ) -> Result<Vec<OptionQuote>> {
        let root = expiry.root.as_str();
        let no_data = || MarketDataError::NoData {
            provider: THETADATA,
            detail: format!("{root} {}", expiry.expiry),
        };
        if !Self::underlying_roots(underlying).iter().any(|r| r == root) {
            return Err(no_data());
        }
        let quotes = self.contract_rows::<QuoteRow>(
            Endpoint::OptionSnapshotQuote,
            Query::new().symbol(root).expiration(expiry.expiry),
        );
        let volume = self.volume_for(root, expiry.expiry);
        let open_interest = self.open_interest_for(root, expiry.expiry);
        let greeks = self.greeks_for(GreeksCall::Snapshot, root, expiry.expiry, None);
        let (entries, volume, open_interest, greeks) =
            futures::join!(quotes, volume, open_interest, greeks);
        let entries = entries?;
        let mut out = Vec::new();
        for entry in entries
            .iter()
            .filter(|e| Self::in_group(e, root, expiry.expiry))
        {
            let Some((row, as_of)) = Self::latest_timed(&entry.data, |r| r.timestamp) else {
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
            let mut quote = Self::quote_from_row(&contract, row, as_of);
            if let Some((traded, close)) = volume.get(&key) {
                quote.volume = *traded;
                if traded.is_some_and(|v| v > 0) {
                    quote.last = close.filter(|c| *c > Decimal::ZERO);
                }
            }
            quote.open_interest = open_interest.as_ref().and_then(|oi| oi.get(&key).copied());
            quote.greeks_hint = greeks.get(&key).copied();
            out.push(quote);
        }
        if out.is_empty() {
            return Err(no_data());
        }
        if !Self::any_market(&out) {
            return Err(MarketDataError::NoData {
                provider: THETADATA,
                detail: format!(
                    "a market in {root} {} (every quote is 0 x 0)",
                    expiry.expiry
                ),
            });
        }
        out.sort_by(|a, b| a.contract.cmp(&b.contract));
        Ok(out)
    }

    async fn expirations_inner(&self, underlying: &str) -> Result<Vec<ChainExpiry>> {
        let today = market_date(self.clock.now());
        let roots = Self::underlying_roots(underlying);
        let answers = join_all(roots.iter().map(|root| {
            self.rows::<ExpirationRow>(Endpoint::OptionListExpirations, Query::new().symbol(root))
        }))
        .await;
        let mut out = Vec::new();
        for (root, answer) in roots.iter().zip(answers) {
            let Some(settlement) = settlement_for_root(underlying, root) else {
                continue;
            };
            for row in answer? {
                // Expired; or an AM monthly on its own expiry date, which has
                // no data that day ("If SPX, there won't be data the same day
                // as expiration") — the same rule `quotable` applies.
                if row.expiration < today
                    || (settlement == Settlement::Am && row.expiration == today)
                {
                    continue;
                }
                out.push(ChainExpiry {
                    expiry: row.expiration,
                    root: root.clone(),
                    settlement,
                    kind: Self::expiry_kind(underlying, root, row.expiration),
                });
            }
        }
        out.sort();
        out.dedup_by(|a, b| a.expiry == b.expiry && a.root == b.root);
        if out.is_empty() {
            return Err(MarketDataError::NoData {
                provider: THETADATA,
                detail: format!("any {underlying} expiration"),
            });
        }
        Ok(out)
    }

    // ------------------------------------------------------------- spot

    async fn index_spot(&self, underlying: &str) -> Result<UnderlyingQuote> {
        let rows: Vec<PriceRow> = self
            .rows(
                Endpoint::IndexSnapshotPrice,
                Query::new().symbol(underlying),
            )
            .await?;
        let Some((last, timestamp)) = rows.iter().find_map(|r| {
            r.price
                .filter(|p| *p > Decimal::ZERO)
                .map(|p| (p, r.timestamp))
        }) else {
            return Err(MarketDataError::NoData {
                provider: THETADATA,
                detail: format!("the {underlying} index price"),
            });
        };
        let as_of = timestamp.map_or_else(|| self.clock.now(), ny_to_utc);
        let change = self.day_change(underlying, last, as_of).await;
        Ok(UnderlyingQuote {
            symbol: underlying.to_string(),
            last,
            change,
            as_of,
        })
    }

    /// An index's open, high and low. Nothing here is recorded in the status:
    /// a plan without it costs three dashes, not the provider's health.
    async fn index_day_range(&self, underlying: &str) -> Result<DayRange> {
        let rows: Vec<OhlcRow> = self
            .rows(Endpoint::IndexSnapshotOhlc, Query::new().symbol(underlying))
            .await?;
        rows.iter()
            .max_by_key(|row| row.timestamp)
            .and_then(OhlcRow::day_range)
            .ok_or_else(|| MarketDataError::NoData {
                provider: THETADATA,
                detail: format!("the {underlying} day range"),
            })
    }
}

#[async_trait]
impl SpotSource for ThetaData {
    fn name(&self) -> &'static str {
        THETADATA
    }

    async fn spot(&self, underlying: &str) -> Result<UnderlyingQuote> {
        let result = if is_index(underlying) {
            self.index_spot(underlying).await.map(|quote| (quote, None))
        } else {
            self.stock_spot(underlying).await
        };
        if index_proxy(underlying).is_some() {
            // XSP's own level is an extra beside its group's: with SPX ÷ 10
            // to fall back on, a plan without it leaves the provider healthy.
            return result.map(|(quote, _)| quote);
        }
        self.record_spot(result.as_ref().map(|_| ()));
        let delayed = result
            .as_ref()
            .ok()
            .and_then(|(_, delayed)| delayed.clone());
        self.record_delayed_spot(delayed);
        result.map(|(quote, _)| quote)
    }

    async fn day_range(&self, underlying: &str) -> Result<DayRange> {
        if is_index(underlying) {
            self.index_day_range(underlying).await
        } else {
            self.stock_day_range(underlying)
        }
    }

    fn health(&self) -> Health {
        self.status().health()
    }
}

#[async_trait]
impl OptionQuoteSource for ThetaData {
    fn name(&self) -> &'static str {
        THETADATA
    }

    async fn quotes(&self, contracts: &[OptionContract]) -> Result<Vec<OptionQuote>> {
        self.quotes_for(contracts, &BTreeSet::new()).await
    }

    async fn quotes_for(
        &self,
        contracts: &[OptionContract],
        parity_only: &BTreeSet<OptionContract>,
    ) -> Result<Vec<OptionQuote>> {
        if contracts.is_empty() {
            return Ok(Vec::new());
        }
        let result = self.quotes_inner(contracts, parity_only).await;
        self.record_options(result.as_ref().map(|_| ()));
        result
    }

    fn health(&self) -> Health {
        self.status().health()
    }

    async fn expirations(&self, underlying: &str) -> Result<Vec<ChainExpiry>> {
        let result = self.expirations_inner(underlying).await;
        self.record_options(result.as_ref().map(|_| ()));
        result
    }

    /// The whole expiry, whatever the window: one request answers it all.
    async fn chain(
        &self,
        underlying: &str,
        expiry: &ChainExpiry,
        _window: Option<(Decimal, Decimal)>,
    ) -> Result<Vec<OptionQuote>> {
        let result = self.chain_inner(underlying, expiry).await;
        self.record_options(result.as_ref().map(|_| ()));
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use rust_decimal_macros::dec;

    fn contract(root: &str, expiry: NaiveDate) -> OptionContract {
        OptionContract {
            underlying: "SPX".into(),
            root: root.into(),
            expiry,
            settlement: settlement_for_root("SPX", root).unwrap_or(Settlement::Pm),
            strike: dec!(6400),
            right: Right::Put,
            multiplier: 100,
        }
    }

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    fn at() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 1, 14, 15, 0).unwrap()
    }

    fn row(bid: Option<Decimal>, ask: Option<Decimal>) -> QuoteRow {
        QuoteRow {
            bid,
            ask,
            ..QuoteRow::default()
        }
    }

    #[test]
    fn zero_by_zero_is_no_market_but_a_zero_bid_is_real() {
        let c = contract("SPXW", day(2026, 9, 18));
        let q = ThetaData::quote_from_row(&c, &row(Some(dec!(0)), Some(dec!(0))), at());
        assert_eq!((q.bid, q.ask, q.mark), (None, None, None));
        let q = ThetaData::quote_from_row(&c, &row(Some(dec!(0)), Some(dec!(0.10))), at());
        assert_eq!(q.bid, Some(dec!(0)));
        assert_eq!(q.ask, Some(dec!(0.10)));
        assert_eq!(q.mark, Some(dec!(0.05)));
        let q = ThetaData::quote_from_row(&c, &row(Some(dec!(-1)), Some(dec!(2))), at());
        assert_eq!((q.bid, q.ask, q.mark), (None, Some(dec!(2)), None));
        let q = ThetaData::quote_from_row(&c, &row(Some(dec!(12.3)), Some(dec!(12.7))), at());
        assert_eq!(q.mark, Some(dec!(12.5)));
        assert_eq!(q.as_of, at());
        assert_eq!(q.contract, c);
        assert!(q.iv_hint.is_none() && q.greeks_hint.is_none() && q.last.is_none());
        // A crossed market is published as it is, with no mark.
        let q = ThetaData::quote_from_row(&c, &row(Some(dec!(3)), Some(dec!(2))), at());
        assert_eq!(q.mark, None);
    }

    fn greeks(iv: Option<f64>, iv_error: Option<f64>) -> GreeksRow {
        GreeksRow {
            delta: Some(-0.25),
            gamma: Some(0.002),
            theta: Some(-1.5),
            vega: Some(512.0),
            implied_vol: iv,
            iv_error,
            ..GreeksRow::default()
        }
    }

    #[test]
    fn greeks_rows_convert_vega_and_keep_gamma_only_from_all() {
        let hint = ThetaData::hint_from_greeks(&greeks(Some(0.2), Some(0.0)), false).unwrap();
        assert_eq!(hint.delta, Some(-0.25));
        assert_eq!(hint.gamma, None);
        assert_eq!(hint.theta, Some(-1.5), "per calendar day already");
        assert_eq!(hint.vega, Some(5.12), "per vol point");
        let hint = ThetaData::hint_from_greeks(&greeks(Some(0.2), None), true).unwrap();
        assert_eq!(hint.gamma, Some(0.002));
    }

    #[test]
    fn unusable_greeks_rows_are_no_hint() {
        for (iv, err) in [
            (None, Some(0.0)),
            (Some(0.0), Some(0.0)),
            (Some(-0.1), Some(0.0)),
            (Some(f64::NAN), Some(0.0)),
            (Some(0.25), Some(100.0)),
            (Some(0.2), Some(IV_ERROR_MAX)),
            (Some(0.2), Some(-IV_ERROR_MAX)),
            (Some(0.2), Some(f64::INFINITY)),
        ] {
            assert!(
                ThetaData::hint_from_greeks(&greeks(iv, err), true).is_none(),
                "{iv:?} {err:?}"
            );
        }
        assert!(ThetaData::hint_from_greeks(&greeks(Some(0.2), Some(0.0999)), true).is_some());
        // Non-finite values are dropped one by one; all gone is no hint.
        let mut row = greeks(Some(0.2), Some(0.0));
        row.delta = Some(f64::NAN);
        let hint = ThetaData::hint_from_greeks(&row, false).unwrap();
        assert_eq!(hint.delta, None);
        assert_eq!(hint.vega, Some(5.12));
        let row = GreeksRow {
            implied_vol: Some(0.2),
            delta: Some(f64::INFINITY),
            ..GreeksRow::default()
        };
        assert!(ThetaData::hint_from_greeks(&row, true).is_none());
    }

    #[test]
    fn expiry_kinds_follow_the_root_and_the_weekday() {
        let kind = |root: &str, d: NaiveDate| ThetaData::expiry_kind("SPX", root, d);
        assert_eq!(kind("SPX", day(2026, 9, 18)), ExpiryKind::Monthly);
        assert_eq!(kind("SPXW", day(2026, 9, 18)), ExpiryKind::Weekly);
        assert_eq!(kind("SPXW", day(2026, 9, 1)), ExpiryKind::Daily);
        assert_eq!(kind("SPXW", day(2026, 9, 5)), ExpiryKind::Unknown);
        assert_eq!(kind("SPXQ", day(2026, 9, 18)), ExpiryKind::Unknown);
        assert_eq!(
            ThetaData::expiry_kind("AAPL", "SPXW", day(2026, 9, 18)),
            ExpiryKind::Unknown
        );
    }

    #[test]
    fn a_single_root_tells_its_monthlies_by_the_date() {
        for symbol in ["XSP", "AAPL"] {
            for (date, kind) in [
                (day(2026, 9, 18), ExpiryKind::Monthly),
                // Juneteenth 2026 is the third Friday: the Thursday before.
                (day(2026, 6, 18), ExpiryKind::Monthly),
                (day(2026, 9, 25), ExpiryKind::Weekly),
                // Good Friday 2026 is April 3rd, not the third Friday.
                (day(2026, 4, 2), ExpiryKind::Weekly),
                (day(2026, 9, 17), ExpiryKind::Daily),
                (day(2026, 9, 21), ExpiryKind::Daily),
                (day(2026, 9, 19), ExpiryKind::Unknown),
            ] {
                assert_eq!(
                    ThetaData::expiry_kind(symbol, symbol, date),
                    kind,
                    "{symbol} {date}"
                );
            }
        }
    }

    #[test]
    fn only_contracts_it_can_quote_today_are_asked_for() {
        let today = day(2026, 9, 18);
        assert!(ThetaData::quotable(&contract("SPXW", today), today));
        assert!(
            !ThetaData::quotable(&contract("SPX", today), today),
            "AM on its expiry date"
        );
        assert!(ThetaData::quotable(
            &contract("SPX", day(2026, 10, 16)),
            today
        ));
        assert!(!ThetaData::quotable(
            &contract("SPXW", day(2026, 9, 17)),
            today
        ));
        let mut xsp = contract("XSP", day(2026, 9, 25));
        xsp.underlying = "XSP".into();
        assert!(
            ThetaData::quotable(&xsp, today),
            "XSP has quotes of its own"
        );
        let mut aapl = contract("AAPL", today);
        aapl.underlying = "AAPL".into();
        assert!(ThetaData::quotable(&aapl, today), "PM on its expiry date");
        assert!(!ThetaData::quotable(
            &contract("SPXQ", day(2026, 9, 25)),
            today
        ));
    }
}
