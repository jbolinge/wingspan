//! Ordered fallback per capability.
//!
//! `spot = ["thetadata", "schwab", "tastytrade", "yfinance", "cache"]` and
//! `options = ["thetadata", "schwab", "tastytrade", "yfinance", "cache",
//! "statement"]` (the 0.8.0 defaults) are two *independent* ladders, which is what lets the app say `LIVE · Schwab` for
//! the index and `OFFLINE · statement marks` for the chain in the same breath.
//!
//! Every rung that is tried and fails leaves a sentence behind, and the
//! sentences ride on the snapshot as `degraded`. That is the whole contract
//! with the UI: the status pill never guesses, it reads.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use wingspan_core::contract::{group_of, index_proxy, OptionContract, DEFAULT_UNDERLYING};
use wingspan_core::market::{Health, MarketSnapshot, OptionQuote, UnderlyingQuote};
use wingspan_pricing::forward::{calibration_candidates, calibration_contracts};
use wingspan_pricing::iv::mark_from_quote;
use wingspan_pricing::position::PositionLeg;

use crate::clock::{system_clock, Clock, FixedClock, MarketCalendar};
use crate::error::{MarketDataError, Result};
use crate::history::{HistoryAt, HistorySource};
use crate::source::{
    health_reason, Capability, ChainExpiry, DayRange, OptionQuoteSource, ProviderHealth, SpotSource,
};

/// SPX lists strikes on a 25-point grid around the money.
pub const DEFAULT_STRIKE_INCREMENT: Decimal = Decimal::from_parts(25, 0, 0, false, 0);

/// How far a product's own level may sit from its index ÷ ratio and still be
/// taken for it. Two prints of one index differ by a delay, not by 5 %: past
/// that the provider answered about something else.
const MAX_PRODUCT_GAP: f64 = 0.05;

/// Lower edge of the option-chain strike window, as a fraction of spot.
pub const CHAIN_WINDOW_LOW: Decimal = Decimal::from_parts(70, 0, 0, false, 2);
/// Upper edge of the option-chain strike window, as a fraction of spot.
pub const CHAIN_WINDOW_HIGH: Decimal = Decimal::from_parts(120, 0, 0, false, 2);

/// The strikes worth asking a per-symbol provider for: `[0.70·spot,
/// 1.20·spot]`, skewed low because the put wing is where an SPX book lives.
/// `None` for a spot that is not a positive price — then the provider is
/// asked for the whole expiry rather than for an empty window.
#[must_use]
pub fn chain_window(spot: Decimal) -> Option<(Decimal, Decimal)> {
    (spot > Decimal::ZERO).then(|| (spot * CHAIN_WINDOW_LOW, spot * CHAIN_WINDOW_HIGH))
}

/// How much of one expiration a chain request wants.
///
/// The Model tab's `16 · 32 · 64` strike buttons show a band around the money
/// that is far narrower than [`chain_window`] on any SPX grid (64 strikes at
/// 100 points is still inside it), so a per-symbol provider need not be asked
/// for more. `All` is the other button: a tail hedge bought for a dollar and
/// a half sits near 0.40 × spot on a six-month put, well below the window,
/// and a chain that stops at 0.70 × spot has no row for it. Only `All` asks
/// for every listed strike.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ChainScope {
    /// Strikes inside [`chain_window`] (stretched to hold the book's and the
    /// model's strikes), which a whole-expiry provider answers with the whole
    /// expiry anyway. The default, and the behaviour before `All` existed.
    #[default]
    Near,
    /// Every strike the provider lists for the expiration.
    All,
}

/// Named providers, before an order is imposed on them.
///
/// Cheap to clone (every provider is behind an `Arc`), and never consumed:
/// [`ProviderRegistry::chain`] borrows it, so the app can keep it for the
/// life of the process and build a history chain from it
/// ([`ProviderRegistry::history_chain_at`]) whenever the user travels.
#[derive(Default, Clone)]
pub struct ProviderRegistry {
    spot: BTreeMap<&'static str, Arc<dyn SpotSource>>,
    options: BTreeMap<&'static str, Arc<dyn OptionQuoteSource>>,
    /// History sources, in registration order — the order their
    /// [`HistoryAt`] adapters are tried in.
    history: Vec<Arc<dyn HistorySource>>,
}

impl std::fmt::Debug for ProviderRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderRegistry")
            .field("spot", &self.spot.keys().collect::<Vec<_>>())
            .field("options", &self.options.keys().collect::<Vec<_>>())
            .field("history", &self.history_names())
            .finish()
    }
}

impl ProviderRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn spot(&mut self, source: Arc<dyn SpotSource>) -> &mut Self {
        self.spot.insert(source.name(), source);
        self
    }

    pub fn options(&mut self, source: Arc<dyn OptionQuoteSource>) -> &mut Self {
        self.options.insert(source.name(), source);
        self
    }

    /// Register one provider under both capabilities.
    pub fn both<P>(&mut self, source: Arc<P>) -> &mut Self
    where
        P: SpotSource + OptionQuoteSource + 'static,
    {
        self.spot.insert(SpotSource::name(&*source), source.clone());
        self.options
            .insert(OptionQuoteSource::name(&*source), source);
        self
    }

    #[must_use]
    pub fn spot_names(&self) -> Vec<&'static str> {
        self.spot.keys().copied().collect()
    }

    #[must_use]
    pub fn option_names(&self) -> Vec<&'static str> {
        self.options.keys().copied().collect()
    }

    /// Register a source of historical market data. Unlike the live
    /// capabilities there is no configured order: every registered history
    /// source is a rung, tried in registration order. Registering a name
    /// twice replaces the first in place.
    pub fn history(&mut self, source: Arc<dyn HistorySource>) -> &mut Self {
        match self.history.iter().position(|h| h.name() == source.name()) {
            Some(i) => self.history[i] = source,
            None => self.history.push(source),
        }
        self
    }

    /// The registered history sources' names, in registration order. Empty
    /// means time travel is unavailable.
    #[must_use]
    pub fn history_names(&self) -> Vec<&'static str> {
        self.history.iter().map(|h| h.name()).collect()
    }

    /// The first instant any registered history source can serve.
    ///
    /// `None` when none is registered — and also when one of them does not
    /// say (its [`HistorySource::earliest`] is `None`): a rung with no known
    /// lower bound may answer anything, so there is no bound to enforce up
    /// front and the provider's own refusal is the answer.
    #[must_use]
    pub fn history_earliest(&self) -> Option<DateTime<Utc>> {
        let mut earliest: Option<DateTime<Utc>> = None;
        for source in &self.history {
            let at = source.earliest()?;
            earliest = Some(earliest.map_or(at, |e| e.min(at)));
        }
        earliest
    }

    /// A [`FallbackChain`] over the past: every history source, fixed at
    /// `at`, as both its spot and its option ladder (in registration order),
    /// with a clock pinned to `at` — so the snapshot's `as_of`, the listing's
    /// "unexpired" and every quote are as of `at`. `None` when no history
    /// source is registered.
    ///
    /// The chain is marked historical, which drops the one live-only
    /// sentence a snapshot can carry: "market closed — spot is the prior
    /// close" is a fact about *now*, and at a historical closing instant the
    /// spot simply *is* that close. Everything else — missing-quote counts,
    /// calibration pairs, dedup, the chain listing — works as for a live
    /// chain.
    #[must_use]
    pub fn history_chain_at(&self, at: DateTime<Utc>) -> Option<FallbackChain> {
        if self.history.is_empty() {
            return None;
        }
        let adapters: Vec<Arc<HistoryAt>> = self
            .history
            .iter()
            .map(|source| Arc::new(HistoryAt::new(source.clone(), at)))
            .collect();
        Some(FallbackChain {
            spot: adapters
                .iter()
                .map(|a| a.clone() as Arc<dyn SpotSource>)
                .collect(),
            options: adapters
                .into_iter()
                .map(|a| a as Arc<dyn OptionQuoteSource>)
                .collect(),
            unknown: Vec::new(),
            calendar: MarketCalendar::default(),
            clock: Arc::new(FixedClock(at)),
            historical: true,
        })
    }

    /// Order the registered providers per capability, reporting any configured
    /// name that matches nothing.
    #[must_use]
    pub fn chain(&self, spot_order: &[String], option_order: &[String]) -> FallbackChain {
        let mut unknown = Vec::new();
        let spot = spot_order
            .iter()
            .filter_map(|name| {
                let found = self.spot.get(name.as_str()).cloned();
                if found.is_none() {
                    unknown.push(format!("no spot source named `{name}` is configured"));
                }
                found
            })
            .collect();
        let options = option_order
            .iter()
            .filter_map(|name| {
                let found = self.options.get(name.as_str()).cloned();
                if found.is_none() {
                    unknown.push(format!("no option source named `{name}` is configured"));
                }
                found
            })
            .collect();
        FallbackChain {
            spot,
            options,
            unknown,
            calendar: MarketCalendar::default(),
            clock: system_clock(),
            historical: false,
        }
    }
}

/// What one snapshot should cover.
#[derive(Debug, Clone)]
pub struct SnapshotRequest {
    /// The group: `SPX` (whose book may hold XSP legs) or a stock.
    pub underlying: String,
    /// The book's own contracts. An XSP leg is quoted under its own symbol;
    /// for the SPXW fallback to be quoted in the same request its proxy has
    /// to be here too, which [`with_proxies`] does.
    pub contracts: Vec<OptionContract>,
    /// When set, ATM call/put pairs are requested alongside the book so
    /// put-call parity can calibrate every expiry's forward: on this grid
    /// for SPX, on [`calibration_candidates`]' strikes for any other group,
    /// whose grid is not known, and for the XSP legs of an SPX book.
    pub strike_increment: Option<Decimal>,
}

impl SnapshotRequest {
    #[must_use]
    pub fn new(underlying: impl Into<String>, contracts: Vec<OptionContract>) -> Self {
        Self {
            underlying: underlying.into(),
            contracts,
            strike_increment: Some(DEFAULT_STRIKE_INCREMENT),
        }
    }
}

/// `contracts` and the [pricing proxy](OptionContract::proxy_contract) of
/// every proxied one — an XSP leg brings the SPXW contract ten times its
/// strike, so the fallback for an XSP contract nobody quotes arrives in the
/// same request. Sorted, each contract once.
#[must_use]
pub fn with_proxies(mut contracts: Vec<OptionContract>) -> Vec<OptionContract> {
    let proxies: Vec<OptionContract> = contracts
        .iter()
        .filter(|c| c.is_proxied())
        .map(OptionContract::proxy_contract)
        .collect();
    contracts.extend(proxies);
    contracts.sort();
    contracts.dedup();
    contracts
}

/// Whether `contract` is on a product priced as a fraction of `group` (XSP in
/// an SPX request).
fn is_product_of(group: &str, contract: &OptionContract) -> bool {
    contract.underlying != group && group_of(&contract.underlying) == group
}

/// The two ordered ladders.
pub struct FallbackChain {
    spot: Vec<Arc<dyn SpotSource>>,
    options: Vec<Arc<dyn OptionQuoteSource>>,
    unknown: Vec<String>,
    calendar: MarketCalendar,
    clock: Arc<dyn Clock>,
    /// Built by [`ProviderRegistry::history_chain_at`]: every rung answers
    /// for one past instant, and the live "market closed" sentence is never
    /// added.
    historical: bool,
}

impl std::fmt::Debug for FallbackChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FallbackChain")
            .field("spot", &self.spot_names())
            .field("options", &self.option_names())
            .field("unknown", &self.unknown)
            .field("calendar", &self.calendar)
            .field("historical", &self.historical)
            .finish_non_exhaustive()
    }
}

impl FallbackChain {
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    #[must_use]
    pub fn calendar(&self) -> &MarketCalendar {
        &self.calendar
    }

    /// The instant this chain resolves at: its clock's `now` — the present
    /// for a live chain, the fixed instant for a historical one.
    #[must_use]
    pub fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    /// Whether this chain answers for a past instant
    /// ([`ProviderRegistry::history_chain_at`]).
    #[must_use]
    pub fn is_historical(&self) -> bool {
        self.historical
    }

    #[must_use]
    pub fn spot_names(&self) -> Vec<&'static str> {
        self.spot.iter().map(|p| p.name()).collect()
    }

    #[must_use]
    pub fn option_names(&self) -> Vec<&'static str> {
        self.options.iter().map(|p| p.name()).collect()
    }

    /// Names that appeared in config but matched no registered provider.
    #[must_use]
    pub fn unknown(&self) -> &[String] {
        &self.unknown
    }

    /// One row per distinct provider, for the data-health tab.
    #[must_use]
    pub fn provider_health(&self) -> Vec<ProviderHealth> {
        let mut rows: BTreeMap<&'static str, (BTreeSet<Capability>, Health)> = BTreeMap::new();
        for p in &self.spot {
            let entry = rows
                .entry(p.name())
                .or_insert_with(|| (BTreeSet::new(), p.health()));
            entry.0.insert(Capability::Spot);
        }
        for p in &self.options {
            let entry = rows
                .entry(p.name())
                .or_insert_with(|| (BTreeSet::new(), p.health()));
            entry.0.insert(Capability::Options);
        }
        rows.into_iter()
            .map(|(name, (capabilities, health))| ProviderHealth {
                name: name.to_string(),
                capabilities: capabilities.into_iter().collect(),
                health,
            })
            .collect()
    }

    /// Walk the spot ladder. Returns the winner plus every reason collected.
    pub async fn resolve_spot(
        &self,
        underlying: &str,
    ) -> (Result<(&'static str, UnderlyingQuote)>, Vec<String>) {
        let mut reasons = self.unknown.clone();
        let mut failures = Vec::new();
        for source in &self.spot {
            match source.spot(underlying).await {
                Ok(quote) => {
                    if let Some(reason) = health_reason(&source.health()) {
                        reasons.push(format!("{}: {reason}", source.name()));
                    }
                    return (Ok((source.name(), quote)), reasons);
                }
                Err(err) => {
                    let line = describe(source.name(), &err);
                    tracing::debug!("spot source failed: {line}");
                    reasons.push(line.clone());
                    failures.push(line);
                }
            }
        }
        if self.spot.is_empty() {
            failures.push("no spot sources are configured".to_string());
        }
        (
            Err(MarketDataError::AllSourcesFailed {
                capability: "spot",
                reasons: failures,
            }),
            reasons,
        )
    }

    /// Walk the option ladder, having first told every candidate what spot we
    /// resolved (the statement source needs it to reprice).
    ///
    /// The winner's sentence counts the contracts it did not quote, except
    /// those in `optional`: contracts asked for on the chance they are listed
    /// (calibration candidates) or that have a fallback of their own (XSP).
    /// `parity_only` is [`OptionQuoteSource::quotes_for`]'s.
    pub async fn resolve_quotes(
        &self,
        contracts: &[OptionContract],
        optional: &BTreeSet<OptionContract>,
        parity_only: &BTreeSet<OptionContract>,
        spot: Option<&UnderlyingQuote>,
    ) -> (Result<(&'static str, Vec<OptionQuote>)>, Vec<String>) {
        let mut reasons = Vec::new();
        let mut failures = Vec::new();
        if let Some(spot) = spot {
            for source in &self.options {
                source.observe_spot(spot);
            }
        }
        for source in &self.options {
            match source.quotes_for(contracts, parity_only).await {
                Ok(quotes) => {
                    if let Some(reason) = health_reason(&source.health()) {
                        reasons.push(format!("{}: {reason}", source.name()));
                    }
                    let counted = contracts.iter().filter(|c| !optional.contains(c)).count();
                    let quoted = quotes
                        .iter()
                        .filter(|q| !optional.contains(&q.contract))
                        .count();
                    let missing = counted.saturating_sub(quoted);
                    if missing > 0 {
                        reasons.push(format!(
                            "{}: {missing} of {counted} contracts were not quoted",
                            source.name(),
                        ));
                    }
                    return (Ok((source.name(), quotes)), reasons);
                }
                Err(err) => {
                    let line = describe(source.name(), &err);
                    tracing::debug!("option source failed: {line}");
                    reasons.push(line.clone());
                    failures.push(line);
                }
            }
        }
        if self.options.is_empty() {
            failures.push("no option sources are configured".to_string());
        }
        (
            Err(MarketDataError::AllSourcesFailed {
                capability: "option",
                reasons: failures,
            }),
            reasons,
        )
    }

    /// Walk the option ladder for the list of expirations.
    ///
    /// The first rung that lists anything wins. A rung that cannot list a
    /// chain at all ([`MarketDataError::Unsupported`] — the cache, statement
    /// marks) is skipped with its sentence; a rung that fails, or answers
    /// with an empty list, is recorded and the walk goes on. Unlike
    /// [`FallbackChain::resolve_quotes`], the winner's own health sentence is
    /// *not* added: the reasons here explain why the listing came from where
    /// it did, and the snapshot already carries every provider's health.
    ///
    /// Returns the expirations sorted by `(expiry, root)` with duplicates of
    /// that pair dropped, and only those not already past in market time.
    pub async fn resolve_expirations(
        &self,
        underlying: &str,
    ) -> (Result<(&'static str, Vec<ChainExpiry>)>, Vec<String>) {
        let today = market_date(&self.calendar, self.clock.now());
        let mut reasons = Vec::new();
        for source in &self.options {
            match source.expirations(underlying).await {
                Ok(mut list) => {
                    list.retain(|e| e.expiry >= today);
                    list.sort();
                    list.dedup_by(|a, b| a.expiry == b.expiry && a.root == b.root);
                    if list.is_empty() {
                        reasons.push(format!(
                            "{}: listed no unexpired {underlying} expirations",
                            source.name()
                        ));
                        continue;
                    }
                    return (Ok((source.name(), list)), reasons);
                }
                Err(err) => reasons.push(Self::chain_failure(source.name(), &err)),
            }
        }
        (
            Err(all_chain_sources_failed(&self.options, &reasons)),
            reasons,
        )
    }

    /// Walk the option ladder for every quote of one `(expiry, root)`, with
    /// the same skip/record rules as [`FallbackChain::resolve_expirations`].
    ///
    /// Quotes for any other expiry or root are dropped (a provider answering
    /// a third Friday may hand back both roots), and the rest come back
    /// sorted by contract with duplicates removed.
    pub async fn resolve_chain(
        &self,
        underlying: &str,
        expiry: &ChainExpiry,
        window: Option<(Decimal, Decimal)>,
    ) -> (Result<(&'static str, Vec<OptionQuote>)>, Vec<String>) {
        let mut reasons = Vec::new();
        for source in &self.options {
            match source.chain(underlying, expiry, window).await {
                Ok(mut quotes) => {
                    quotes.retain(|q| {
                        expiry.contains(&q.contract) && q.contract.underlying == underlying
                    });
                    quotes.sort_by(|a, b| a.contract.cmp(&b.contract));
                    quotes.dedup_by(|a, b| a.contract == b.contract);
                    if quotes.is_empty() {
                        reasons.push(format!(
                            "{}: quoted nothing for {underlying} {} {}",
                            source.name(),
                            expiry.root,
                            expiry.expiry
                        ));
                        continue;
                    }
                    return (Ok((source.name(), quotes)), reasons);
                }
                Err(err) => reasons.push(Self::chain_failure(source.name(), &err)),
            }
        }
        (
            Err(all_chain_sources_failed(&self.options, &reasons)),
            reasons,
        )
    }

    /// One `degraded` sentence for a rung of the chain ladder that did not
    /// answer. Logged at debug only for a real failure — an unsupported rung
    /// is configuration, not an event.
    fn chain_failure(name: &'static str, err: &MarketDataError) -> String {
        let line = describe(name, err);
        if !err.is_unsupported() {
            tracing::debug!("option chain source failed: {line}");
        }
        line
    }

    /// The level of `product` (XSP), asked of the rung that served the index
    /// and of no other: a lower rung's may be delayed, and would stand beside
    /// a real-time SPX (and be filed as XSP's close) with nothing saying so.
    /// Quiet about failures: the level is for display and settlement, and the
    /// caller says once that there is none.
    async fn product_level(
        &self,
        product: &str,
        ratio: u32,
        from: &str,
        index: &UnderlyingQuote,
    ) -> Option<UnderlyingQuote> {
        let expected = index.last.to_f64()? / f64::from(ratio);
        let source = self.spot.iter().find(|s| s.name() == from)?;
        match source.spot(product).await {
            Ok(quote) => {
                let level = quote.last.to_f64().unwrap_or_default();
                if (level / expected - 1.0).abs() <= MAX_PRODUCT_GAP {
                    return Some(UnderlyingQuote {
                        symbol: product.to_string(),
                        ..quote
                    });
                }
                tracing::warn!(
                    "{from}: ignoring a {product} level of {level}, far from {expected}"
                );
            }
            Err(err) => tracing::debug!("no {product} level: {}", describe(from, &err)),
        }
        None
    }

    /// The day range of `product`, asked of the spot rung named `from` (the
    /// one the price beside it came from) and of no other. `None`, with a
    /// debug line, for every reason there is none.
    pub async fn day_range(&self, product: &str, from: &str) -> Option<DayRange> {
        let source = self.spot.iter().find(|s| s.name() == from)?;
        match source.day_range(product).await {
            Ok(range) => Some(range),
            Err(err) => {
                tracing::debug!("no {product} day range: {}", describe(from, &err));
                None
            }
        }
    }

    /// Resolve both capabilities into one coherent snapshot.
    ///
    /// The order matters: the spot is resolved first so the ATM calibration
    /// pairs can be chosen around it and requested *with* the book, which is
    /// what makes put-call parity forwards possible at all.
    ///
    /// An XSP leg in an SPX request is asked for under its own symbol, with
    /// ATM candidates and the XSP level of its own. All of that is optional:
    /// what is missing falls back to SPXW ÷ 10 in the pricing layer, and one
    /// sentence here says so.
    pub async fn snapshot(&self, request: &SnapshotRequest) -> Result<MarketSnapshot> {
        let now = self.clock.now();
        let (spot, mut degraded) = self.resolve_spot(&request.underlying).await;
        let (spot_source, spot) = spot?;

        // The proxied products of this group that the request holds legs on.
        let mut products: BTreeMap<&str, (u32, Vec<&OptionContract>)> = BTreeMap::new();
        for contract in &request.contracts {
            if !is_product_of(&request.underlying, contract) {
                continue;
            }
            if let Some((_, ratio)) = index_proxy(&contract.underlying) {
                products
                    .entry(&contract.underlying)
                    .or_insert_with(|| (ratio, Vec::new()))
                    .1
                    .push(contract);
            }
        }

        let mut wanted = request.contracts.clone();
        let mut candidates = Vec::new();
        let level = spot.last.to_f64().filter(|s| *s > 0.0);
        if let (Some(increment), Some(level)) = (request.strike_increment, level) {
            let legs_of = |contracts: &[&OptionContract]| -> Vec<PositionLeg> {
                contracts
                    .iter()
                    .map(|c| PositionLeg::new((*c).clone(), 1))
                    .collect()
            };
            if request.underlying == DEFAULT_UNDERLYING {
                let legs = legs_of(&request.contracts.iter().collect::<Vec<_>>());
                wanted.extend(calibration_contracts(&legs, level, increment));
            } else {
                let own: Vec<&OptionContract> = request
                    .contracts
                    .iter()
                    .filter(|c| c.underlying == request.underlying)
                    .collect();
                candidates.extend(calibration_candidates(&legs_of(&own), level));
            }
            for (ratio, legs) in products.values() {
                candidates.extend(calibration_candidates(
                    &legs_of(legs),
                    level / f64::from(*ratio),
                ));
            }
        }
        // A candidate the book holds, or the known grid asked for, counts as
        // any other contract; every XSP contract has the proxy to fall back
        // on.
        let asked: BTreeSet<&OptionContract> = wanted.iter().collect();
        let mut optional: BTreeSet<OptionContract> = candidates
            .iter()
            .filter(|c| !asked.contains(c))
            .cloned()
            .collect();
        // Quoted for put-call parity alone: nobody reads their greeks.
        let parity_only = optional.clone();
        optional.extend(
            products
                .values()
                .flat_map(|(_, legs)| legs.iter().copied().cloned()),
        );
        wanted.extend(candidates);
        wanted.sort();
        wanted.dedup();

        // Before the quotes: a refused XSP level must not be the last thing a
        // provider's health remembers.
        let mut product_spots = Vec::new();
        let mut missing_levels = Vec::new();
        for (product, (ratio, _)) in &products {
            match self
                .product_level(product, *ratio, spot_source, &spot)
                .await
            {
                Some(quote) => product_spots.push(quote),
                None => missing_levels.push(format!(
                    "{product} level taken as {} ÷ {ratio} (no {product} level from {spot_source})",
                    request.underlying
                )),
            }
        }

        let (quotes, quote_reasons) = self
            .resolve_quotes(&wanted, &optional, &parity_only, Some(&spot))
            .await;
        degraded.extend(quote_reasons);
        let (option_source, quotes) = quotes?;
        for (product, (ratio, legs)) in &products {
            degraded.extend(proxied_sentence(
                product,
                *ratio,
                legs,
                &quotes,
                option_source,
                now,
            ));
        }
        degraded.extend(missing_levels);

        // A fact about the present only: at a historical closing instant the
        // spot is not "the prior close", it is the close.
        if !self.historical {
            if let Some(closed) = self.calendar.closed_reason(now) {
                degraded.push(closed);
            }
        }
        // The two ladders overlap (a dead provider fails both), so dedupe
        // globally rather than only on consecutive lines.
        let mut seen = BTreeSet::new();
        degraded.retain(|reason| seen.insert(reason.clone()));

        Ok(MarketSnapshot {
            as_of: now,
            spot_source: spot_source.to_string(),
            option_source: option_source.to_string(),
            degraded,
            spot,
            quotes,
            forwards: BTreeMap::new(),
            product_spots,
        })
    }
}

/// What to say when some or all of `legs` (all on `product`) came back with
/// no price of their own, and so are priced off the proxy. A leg already past
/// its settlement is not priced off anything, so it does not count.
fn proxied_sentence(
    product: &str,
    ratio: u32,
    legs: &[&OptionContract],
    quotes: &[OptionQuote],
    source: &str,
    now: DateTime<Utc>,
) -> Option<String> {
    let own: BTreeSet<&OptionContract> = quotes
        .iter()
        .filter(|q| mark_from_quote(q).is_ok())
        .map(|q| &q.contract)
        .collect();
    let alive: BTreeSet<&OptionContract> = legs
        .iter()
        .copied()
        .filter(|c| c.expiry_instant() > now)
        .collect();
    let missing = alive.iter().filter(|c| !own.contains(*c)).count();
    let proxy = alive.first()?.proxy_contract();
    if missing == 0 {
        None
    } else if missing == alive.len() {
        Some(format!(
            "{product} priced from {} (no {product} quotes from {source})",
            proxy.underlying
        ))
    } else {
        Some(format!(
            "{missing} of {} {product} contracts priced from {} ÷ {ratio} (no {product} quote from {source})",
            alive.len(),
            proxy.root
        ))
    }
}

/// The calendar date of `at` in the calendar's market time (America/New_York
/// by default) — what "unexpired" and `dte` are measured from.
#[must_use]
pub fn market_date(
    calendar: &MarketCalendar,
    at: chrono::DateTime<chrono::Utc>,
) -> chrono::NaiveDate {
    at.with_timezone(&calendar.tz).date_naive()
}

/// The error for a chain ladder on which no rung answered: every rung's
/// sentence, so the 503 the app turns it into can say why.
fn all_chain_sources_failed(
    options: &[Arc<dyn OptionQuoteSource>],
    reasons: &[String],
) -> MarketDataError {
    let mut reasons = reasons.to_vec();
    if options.is_empty() {
        reasons.push("no option sources are configured".to_string());
    }
    MarketDataError::AllSourcesFailed {
        capability: "option chain",
        reasons,
    }
}

/// A failure line for the `degraded` list, without stuttering the provider
/// name when the error already carries it.
fn describe(name: &str, err: &MarketDataError) -> String {
    if err.provider() == name {
        err.to_string()
    } else {
        format!("{name}: {err}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::FixedClock;
    use crate::provider;
    use crate::testing::{contract, FailingSource};
    use crate::{FixtureConfig, FixtureSource};
    use chrono::{TimeZone, Utc};
    use wingspan_core::contract::Right;

    fn order(names: &[&str]) -> Vec<String> {
        names.iter().map(ToString::to_string).collect()
    }

    fn open_clock() -> Arc<dyn Clock> {
        // A Monday, 12:00 New York.
        Arc::new(FixedClock(
            Utc.with_ymd_and_hms(2026, 8, 31, 16, 0, 0).unwrap(),
        ))
    }

    fn fixture(clock: &Arc<dyn Clock>) -> Arc<FixtureSource> {
        Arc::new(FixtureSource::new(FixtureConfig::default()).with_clock(clock.clone()))
    }

    #[tokio::test]
    async fn the_first_working_provider_wins_and_the_failures_are_recorded() {
        let clock = open_clock();
        let mut registry = ProviderRegistry::new();
        registry
            .both(Arc::new(FailingSource::new(
                provider::SCHWAB,
                "token file missing",
            )))
            .both(fixture(&clock));
        let chain = registry
            .chain(
                &order(&[provider::SCHWAB, provider::FIXTURE]),
                &order(&[provider::SCHWAB, provider::FIXTURE]),
            )
            .with_clock(clock);
        let request = SnapshotRequest::new("SPX", vec![contract(7325, Right::Put)]);
        let snapshot = chain.snapshot(&request).await.unwrap();
        assert_eq!(snapshot.spot_source, provider::FIXTURE);
        assert_eq!(snapshot.option_source, provider::FIXTURE);
        assert!(
            snapshot
                .degraded
                .iter()
                .any(|d| d.contains("schwab") && d.contains("token file missing")),
            "{:?}",
            snapshot.degraded
        );
        assert!(
            snapshot.degraded.iter().any(|d| d.contains("fixture")),
            "the winning provider's own degradation must ride along too: {:?}",
            snapshot.degraded
        );
    }

    #[tokio::test]
    async fn capabilities_fall_back_independently() {
        let clock = open_clock();
        let mut registry = ProviderRegistry::new();
        registry
            .spot(Arc::new(FailingSource::new(
                provider::YFINANCE,
                "Yahoo error",
            )))
            .both(fixture(&clock));
        // yfinance can serve neither here, but it is only listed for spot.
        let chain = registry
            .chain(
                &order(&[provider::YFINANCE, provider::FIXTURE]),
                &order(&[provider::FIXTURE]),
            )
            .with_clock(clock);
        let snapshot = chain
            .snapshot(&SnapshotRequest::new(
                "SPX",
                vec![contract(7325, Right::Put)],
            ))
            .await
            .unwrap();
        assert_eq!(snapshot.spot_source, provider::FIXTURE);
        assert_eq!(snapshot.option_source, provider::FIXTURE);
        assert!(snapshot.degraded.iter().any(|d| d.starts_with("yfinance ")));
    }

    #[tokio::test]
    async fn calibration_pairs_are_requested_alongside_the_book() {
        let clock = open_clock();
        let mut registry = ProviderRegistry::new();
        registry.both(fixture(&clock));
        let chain = registry
            .chain(&order(&[provider::FIXTURE]), &order(&[provider::FIXTURE]))
            .with_clock(clock);
        let book = vec![contract(7325, Right::Put), contract(8200, Right::Call)];
        let snapshot = chain
            .snapshot(&SnapshotRequest::new("SPX", book.clone()))
            .await
            .unwrap();
        // The book plus one ATM call/put pair for its single expiry.
        assert_eq!(snapshot.quotes.len(), book.len() + 2);
        let atm: Vec<_> = snapshot
            .quotes
            .iter()
            .map(|q| q.contract.strike)
            .filter(|s| *s == Decimal::from(7750))
            .collect();
        assert_eq!(atm.len(), 2, "an ATM call and put on the 25-point grid");

        // Turning it off asks for the book and nothing else.
        let bare = SnapshotRequest {
            strike_increment: None,
            ..SnapshotRequest::new("SPX", book.clone())
        };
        assert_eq!(
            chain.snapshot(&bare).await.unwrap().quotes.len(),
            book.len()
        );
    }

    #[tokio::test]
    async fn everything_failing_is_an_error_that_names_every_reason() {
        let mut registry = ProviderRegistry::new();
        registry.both(Arc::new(FailingSource::new(provider::SCHWAB, "no token")));
        registry.both(Arc::new(FailingSource::new(provider::CACHE, "empty")));
        let chain = registry.chain(
            &order(&[provider::SCHWAB, provider::CACHE]),
            &order(&[provider::SCHWAB]),
        );
        let err = chain
            .snapshot(&SnapshotRequest::new("SPX", vec![]))
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("no spot source succeeded"), "{text}");
        assert!(
            text.contains("no token") && text.contains("empty"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn unknown_provider_names_are_reported_not_ignored() {
        let clock = open_clock();
        let mut registry = ProviderRegistry::new();
        registry.both(fixture(&clock));
        let chain = registry
            .chain(
                &order(&["nosuchthing", provider::FIXTURE]),
                &order(&[provider::FIXTURE]),
            )
            .with_clock(clock);
        assert_eq!(chain.unknown().len(), 1);
        let snapshot = chain
            .snapshot(&SnapshotRequest::new("SPX", vec![]))
            .await
            .unwrap();
        assert!(
            snapshot.degraded.iter().any(|d| d.contains("nosuchthing")),
            "{:?}",
            snapshot.degraded
        );
    }

    #[tokio::test]
    async fn off_hours_the_snapshot_says_the_spot_is_a_close() {
        // Saturday.
        let clock: Arc<dyn Clock> = Arc::new(FixedClock(
            Utc.with_ymd_and_hms(2026, 8, 29, 16, 0, 0).unwrap(),
        ));
        let mut registry = ProviderRegistry::new();
        registry.both(fixture(&clock));
        let chain = registry
            .chain(&order(&[provider::FIXTURE]), &order(&[provider::FIXTURE]))
            .with_clock(clock);
        let snapshot = chain
            .snapshot(&SnapshotRequest::new("SPX", vec![]))
            .await
            .unwrap();
        let closed = snapshot
            .degraded
            .iter()
            .find(|d| d.contains("market closed"))
            .expect("a closed-market reason");
        assert!(closed.contains("weekend"), "{closed}");
        assert!(closed.contains("2026-08-28 close"), "{closed}");
    }

    #[tokio::test]
    async fn missing_quotes_are_counted_in_the_reasons() {
        let clock = open_clock();
        let mut registry = ProviderRegistry::new();
        registry
            .spot(fixture(&clock))
            .options(Arc::new(crate::testing::PartialQuotes::new(1)));
        let chain = registry
            .chain(
                &order(&[provider::FIXTURE]),
                &order(&[crate::testing::PARTIAL]),
            )
            .with_clock(clock);
        let book = vec![contract(7325, Right::Put), contract(8200, Right::Call)];
        let snapshot = chain
            .snapshot(&SnapshotRequest {
                strike_increment: None,
                ..SnapshotRequest::new("SPX", book)
            })
            .await
            .unwrap();
        assert!(
            snapshot
                .degraded
                .iter()
                .any(|d| d.contains("1 of 2 contracts were not quoted")),
            "{:?}",
            snapshot.degraded
        );
    }

    fn oct_monthly() -> ChainExpiry {
        ChainExpiry {
            expiry: chrono::NaiveDate::from_ymd_opt(2026, 10, 16).unwrap(),
            root: "SPX".into(),
            settlement: wingspan_core::contract::Settlement::Am,
            kind: crate::source::ExpiryKind::Monthly,
        }
    }

    #[tokio::test]
    async fn the_chain_ladder_skips_unsupported_and_failing_rungs_and_says_so() {
        let clock = open_clock();
        let mut registry = ProviderRegistry::new();
        registry
            .both(Arc::new(FailingSource::new(provider::SCHWAB, "no token")))
            .options(Arc::new(crate::testing::PartialQuotes::new(1)))
            .both(fixture(&clock));
        let chain = registry
            .chain(
                &order(&[provider::FIXTURE]),
                &order(&[provider::SCHWAB, crate::testing::PARTIAL, provider::FIXTURE]),
            )
            .with_clock(clock.clone());

        let (listing, reasons) = chain.resolve_expirations("SPX").await;
        let (source, expirations) = listing.unwrap();
        assert_eq!(source, provider::FIXTURE);
        assert_eq!(
            reasons,
            vec![
                "schwab is not configured: no token".to_string(),
                "partial: cannot list option chains".to_string(),
            ],
            "one sentence per rung; the winner's own health is not repeated"
        );
        assert!(expirations.windows(2).all(|w| w[0] < w[1]));
        let today = market_date(chain.calendar(), clock.now());
        assert!(expirations.iter().all(|e| e.expiry >= today));

        let (quotes, reasons) = chain.resolve_chain("SPX", &oct_monthly(), None).await;
        let (source, quotes) = quotes.unwrap();
        assert_eq!(source, provider::FIXTURE);
        assert_eq!(reasons.len(), 2);
        assert_eq!(reasons[1], "partial: cannot quote an option chain");
        assert!(quotes.iter().all(|q| oct_monthly().contains(&q.contract)));
    }

    /// Answers every chain request with a mess: the other root of the same
    /// third Friday, a duplicate, another expiry, out of order — or, for an
    /// expiry it is not asked about, nothing at all.
    #[derive(Debug)]
    struct MessyChain;

    #[async_trait::async_trait]
    impl OptionQuoteSource for MessyChain {
        fn name(&self) -> &'static str {
            "messy"
        }

        async fn quotes(&self, _contracts: &[OptionContract]) -> Result<Vec<OptionQuote>> {
            Ok(Vec::new())
        }

        fn health(&self) -> Health {
            Health::Ready
        }

        async fn expirations(&self, _underlying: &str) -> Result<Vec<ChainExpiry>> {
            let past = ChainExpiry {
                expiry: chrono::NaiveDate::from_ymd_opt(2026, 8, 28).unwrap(),
                ..oct_monthly()
            };
            let weekly = ChainExpiry {
                root: "SPXW".into(),
                settlement: wingspan_core::contract::Settlement::Pm,
                kind: crate::source::ExpiryKind::Weekly,
                ..oct_monthly()
            };
            Ok(vec![weekly.clone(), oct_monthly(), past, weekly])
        }

        async fn chain(
            &self,
            _underlying: &str,
            expiry: &ChainExpiry,
            _window: Option<(Decimal, Decimal)>,
        ) -> Result<Vec<OptionQuote>> {
            if *expiry != oct_monthly() {
                return Ok(Vec::new());
            }
            let source = FixtureSource::default().with_clock(open_clock());
            let at = |strike: i64, root: &str, day: u32| {
                let mut c = contract(strike, Right::Put);
                c.root = root.into();
                c.expiry = chrono::NaiveDate::from_ymd_opt(2026, 10, day).unwrap();
                source.quote_at(&c, open_clock().now())
            };
            Ok(vec![
                at(7600, "SPX", 16),
                at(7500, "SPXW", 16),
                at(7500, "SPX", 16),
                at(7600, "SPX", 16),
                at(7500, "SPX", 23),
            ])
        }
    }

    #[tokio::test]
    async fn chain_answers_are_sorted_deduplicated_and_kept_to_the_asked_expiry() {
        let mut registry = ProviderRegistry::new();
        registry.options(Arc::new(MessyChain));
        let chain = registry
            .chain(&[], &order(&["messy"]))
            .with_clock(open_clock());

        let (listing, _) = chain.resolve_expirations("SPX").await;
        let (_, listed) = listing.unwrap();
        let shown: Vec<_> = listed.iter().map(|e| (e.expiry, e.root.as_str())).collect();
        assert_eq!(
            shown,
            vec![
                (oct_monthly().expiry, "SPX"),
                (oct_monthly().expiry, "SPXW")
            ],
            "the past date is dropped, the duplicate weekly listed once, SPX first"
        );

        let (quotes, reasons) = chain.resolve_chain("SPX", &oct_monthly(), None).await;
        assert!(reasons.is_empty());
        let strikes: Vec<_> = quotes
            .unwrap()
            .1
            .iter()
            .map(|q| (q.contract.root.clone(), q.contract.strike))
            .collect();
        assert_eq!(
            strikes,
            vec![
                ("SPX".to_string(), Decimal::from(7500)),
                ("SPX".to_string(), Decimal::from(7600)),
            ]
        );
    }

    #[tokio::test]
    async fn an_empty_answer_falls_through_to_the_next_rung() {
        let clock = open_clock();
        let mut registry = ProviderRegistry::new();
        registry.options(Arc::new(MessyChain)).both(fixture(&clock));
        let chain = registry
            .chain(&[], &order(&["messy", provider::FIXTURE]))
            .with_clock(clock);
        let weekly = ChainExpiry {
            expiry: chrono::NaiveDate::from_ymd_opt(2026, 10, 23).unwrap(),
            root: "SPXW".into(),
            settlement: wingspan_core::contract::Settlement::Pm,
            kind: crate::source::ExpiryKind::Weekly,
        };
        let (quotes, reasons) = chain.resolve_chain("SPX", &weekly, None).await;
        assert_eq!(quotes.unwrap().0, provider::FIXTURE);
        assert_eq!(
            reasons,
            vec!["messy: quoted nothing for SPX SPXW 2026-10-23"]
        );
    }

    #[tokio::test]
    async fn an_empty_option_ladder_says_so() {
        let chain = ProviderRegistry::new().chain(&[], &[]);
        let (listing, reasons) = chain.resolve_expirations("SPX").await;
        assert!(reasons.is_empty());
        let err = listing.unwrap_err().to_string();
        assert!(err.contains("no option sources are configured"), "{err}");
    }

    #[test]
    fn the_chain_window_is_seventy_to_a_hundred_and_twenty_percent_of_spot() {
        assert_eq!(
            chain_window(Decimal::from(7750)),
            Some((Decimal::from(5425), Decimal::from(9300)))
        );
        assert_eq!(chain_window(Decimal::ZERO), None);
        assert_eq!(chain_window(Decimal::from(-1)), None);
    }

    fn ny(y: i32, m: u32, d: u32, h: u32, mi: u32) -> chrono::DateTime<Utc> {
        chrono_tz::America::New_York
            .with_ymd_and_hms(y, m, d, h, mi, 0)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn history_fixture() -> Arc<FixtureSource> {
        Arc::new(
            FixtureSource::new(FixtureConfig::default())
                .with_clock(open_clock())
                .with_history_anchor(ny(2026, 8, 31, 12, 0)),
        )
    }

    #[tokio::test]
    async fn without_a_history_source_there_is_no_history_chain() {
        let clock = open_clock();
        let mut registry = ProviderRegistry::new();
        registry.both(fixture(&clock));
        assert!(registry.history_names().is_empty());
        assert_eq!(registry.history_earliest(), None);
        assert!(registry.history_chain_at(ny(2026, 8, 24, 11, 0)).is_none());
        assert!(!registry
            .chain(&order(&[provider::FIXTURE]), &order(&[provider::FIXTURE]))
            .is_historical());
    }

    #[tokio::test]
    async fn a_history_chain_resolves_the_past_like_a_live_chain_resolves_the_present() {
        let clock = open_clock();
        let history = history_fixture();
        let mut registry = ProviderRegistry::new();
        registry.both(fixture(&clock)).history(history.clone());
        // The live chain can still be built, and the registry is not spent.
        let live = registry
            .chain(&order(&[provider::FIXTURE]), &order(&[provider::FIXTURE]))
            .with_clock(clock.clone());
        assert_eq!(registry.history_names(), vec![provider::FIXTURE]);

        let at = ny(2026, 8, 24, 11, 15);
        let past = registry.history_chain_at(at).unwrap();
        assert!(past.is_historical());
        assert_eq!(past.now(), at);
        assert_eq!(past.spot_names(), vec![provider::FIXTURE]);
        assert_eq!(past.option_names(), vec![provider::FIXTURE]);
        assert!(past.unknown().is_empty());

        let book = vec![contract(7325, Right::Put), contract(8200, Right::Call)];
        let snapshot = past
            .snapshot(&SnapshotRequest::new("SPX", book.clone()))
            .await
            .unwrap();
        assert_eq!(snapshot.as_of, at);
        assert_eq!(snapshot.spot.as_of, at);
        assert_eq!(snapshot.spot_source, provider::FIXTURE);
        assert_eq!(
            snapshot.spot.last,
            Decimal::try_from(history.history_spot(at)).unwrap()
        );
        // The book plus its ATM calibration pair, all quoted at `at`.
        assert_eq!(snapshot.quotes.len(), book.len() + 2);
        assert!(snapshot.quotes.iter().all(|q| q.as_of == at));
        let live_snapshot = live
            .snapshot(&SnapshotRequest::new("SPX", book))
            .await
            .unwrap();
        assert_ne!(snapshot.spot.last, live_snapshot.spot.last);
        // The fixture's own "not live data" sentence rides along, as live.
        assert!(snapshot.degraded.iter().any(|d| d.starts_with("fixture: ")));

        // The listing is as of `at`'s date: that Monday is still listed.
        let (listing, _) = past.resolve_expirations("SPX").await;
        let (_, listed) = listing.unwrap();
        assert_eq!(
            listed[0].expiry,
            chrono::NaiveDate::from_ymd_opt(2026, 8, 24).unwrap()
        );
    }

    #[tokio::test]
    async fn at_a_historical_close_the_spot_is_the_close_not_a_market_closed_caveat() {
        let mut registry = ProviderRegistry::new();
        registry.history(history_fixture());
        // Friday's closing instant, and a Saturday: both off-session.
        for at in [ny(2026, 8, 28, 16, 0), ny(2026, 8, 29, 12, 0)] {
            let snapshot = registry
                .history_chain_at(at)
                .unwrap()
                .snapshot(&SnapshotRequest::new(
                    "SPX",
                    vec![contract(7325, Right::Put)],
                ))
                .await
                .unwrap();
            assert!(
                !snapshot
                    .degraded
                    .iter()
                    .any(|d| d.contains("market closed")),
                "{at}: {:?}",
                snapshot.degraded
            );
        }
    }

    #[tokio::test]
    async fn a_history_rung_with_no_data_falls_through_and_says_why() {
        // Two history sources: the first's archive starts later than the
        // second's, so a time between them is served by the second.
        #[derive(Debug)]
        struct Renamed(Arc<FixtureSource>);
        #[async_trait::async_trait]
        impl HistorySource for Renamed {
            fn name(&self) -> &'static str {
                "archive"
            }
            fn health(&self) -> Health {
                Health::Ready
            }
            fn earliest(&self) -> Option<chrono::DateTime<Utc>> {
                HistorySource::earliest(&*self.0)
            }
            async fn spot_at(
                &self,
                underlying: &str,
                at: chrono::DateTime<Utc>,
            ) -> Result<UnderlyingQuote> {
                self.0.spot_at(underlying, at).await
            }
            async fn quotes_at(
                &self,
                contracts: &[OptionContract],
                at: chrono::DateTime<Utc>,
            ) -> Result<Vec<OptionQuote>> {
                self.0.quotes_at(contracts, at).await
            }
            async fn expirations_at(
                &self,
                underlying: &str,
                at: chrono::DateTime<Utc>,
            ) -> Result<Vec<ChainExpiry>> {
                self.0.expirations_at(underlying, at).await
            }
            async fn chain_at(
                &self,
                underlying: &str,
                expiry: &ChainExpiry,
                window: Option<(Decimal, Decimal)>,
                at: chrono::DateTime<Utc>,
            ) -> Result<Vec<OptionQuote>> {
                self.0.chain_at(underlying, expiry, window, at).await
            }
        }
        let late = Arc::new(
            FixtureSource::new(FixtureConfig::default()).with_history_anchor(ny(2027, 3, 1, 12, 0)),
        );
        let mut registry = ProviderRegistry::new();
        registry
            .history(Arc::new(Renamed(late)))
            .history(history_fixture());
        assert_eq!(registry.history_names(), vec!["archive", provider::FIXTURE]);
        // The earliest either can serve.
        assert_eq!(registry.history_earliest(), Some(ny(2025, 8, 30, 12, 0)));

        let at = ny(2025, 12, 1, 12, 0);
        let snapshot = registry
            .history_chain_at(at)
            .unwrap()
            .snapshot(&SnapshotRequest::new(
                "SPX",
                vec![contract(7325, Right::Put)],
            ))
            .await
            .unwrap();
        assert_eq!(snapshot.spot_source, provider::FIXTURE);
        assert!(
            snapshot
                .degraded
                .iter()
                .any(|d| d.starts_with("archive: ") && d.contains("no historical data")),
            "{:?}",
            snapshot.degraded
        );

        // Before both: an error carrying every rung's sentence.
        let err = registry
            .history_chain_at(ny(2025, 1, 2, 12, 0))
            .unwrap()
            .snapshot(&SnapshotRequest::new("SPX", vec![]))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(err.matches("no historical data").count(), 2, "{err}");
        assert!(err.contains("archive: "), "{err}");
    }

    #[test]
    fn re_registering_a_history_source_replaces_it_and_an_unbounded_one_has_no_earliest() {
        let mut registry = ProviderRegistry::new();
        registry.history(history_fixture());
        let unanchored = Arc::new(FixtureSource::new(FixtureConfig::default()));
        registry.history(unanchored);
        assert_eq!(registry.history_names(), vec![provider::FIXTURE]);
        assert_eq!(
            registry.history_earliest(),
            None,
            "an unanchored fixture serves any instant"
        );
        let cloned = registry.clone();
        assert_eq!(cloned.history_names(), registry.history_names());
    }

    #[tokio::test]
    async fn provider_health_lists_each_provider_once_with_its_capabilities() {
        let clock = open_clock();
        let mut registry = ProviderRegistry::new();
        registry.both(fixture(&clock));
        registry.spot(Arc::new(FailingSource::new(provider::SCHWAB, "no token")));
        let chain = registry.chain(
            &order(&[provider::SCHWAB, provider::FIXTURE]),
            &order(&[provider::FIXTURE]),
        );
        let rows = chain.provider_health();
        assert_eq!(rows.len(), 2);
        let fixture_row = rows.iter().find(|r| r.name == provider::FIXTURE).unwrap();
        assert_eq!(
            fixture_row.capabilities,
            vec![Capability::Spot, Capability::Options]
        );
        let schwab_row = rows.iter().find(|r| r.name == provider::SCHWAB).unwrap();
        assert_eq!(schwab_row.capabilities, vec![Capability::Spot]);
        assert!(matches!(schwab_row.health, Health::Unavailable(_)));
    }
}
