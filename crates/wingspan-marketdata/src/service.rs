//! The live market: one snapshot, atomically swapped, broadcast on change.
//!
//! Everything above this line is request/response. Here it becomes a running
//! thing: a background task that re-resolves the fallback chain every fifteen
//! seconds in the session and every five minutes outside it, publishes the
//! result into an [`arc_swap`] cell (so a Tauri command reads it without
//! locking or awaiting), pushes it down a [`tokio::sync::watch`] channel (so
//! the event pump has something to forward to the webview, and the dev
//! server's SSE endpoint something to stream), and persists it to the cache
//! (so tomorrow's cold start has a market to show).
//!
//! Forward calibration happens here rather than in the app because this is
//! the layer that knows the ATM pairs were requested in the first place — the
//! snapshot that leaves this module already carries its `forwards`, and
//! `wingspan-pricing` will trust them.
//!
//! # The option chain
//!
//! The Model tab's chain is request/response rather than part of the loop:
//! [`MarketService::expirations`] and [`MarketService::chain`] walk the option
//! ladder on demand and keep the answer in memory — the listing for
//! [`EXPIRATIONS_TTL`], each expiry's quotes for one refresh cadence — so a
//! re-render, or the refetch every `snapshot` event triggers, costs a provider
//! nothing. Neither is ever written to disk: the persisted
//! [`CachedSnapshot`] is the book's market, and a chain hours old is better
//! re-fetched than resurrected. Contracts the user is *modelling* are another
//! matter: they join the refresh loop's universe through
//! [`MarketService::set_extra_universe`], so a modeled leg is priced off its
//! own quote in the same snapshot as the book.
//!
//! # The Model tab's underlying row
//!
//! [`MarketService::day_range`] and [`MarketService::atm_quotes`] are on
//! demand like the chain, cached for one refresh cadence and dropped with the
//! chain caches. Neither is part of a snapshot: a refresh never asks for them
//! and a missing one never becomes a degraded sentence.
//!
//! # History mode (time travel)
//!
//! The service can be switched, in place, to answer for a past instant:
//! [`MarketService::enter_history`] installs a [`FallbackChain`] pinned at
//! `T` (built by
//! [`ProviderRegistry::history_chain_at`](crate::ProviderRegistry::history_chain_at))
//! together with a snapshot the caller already resolved through it with
//! [`MarketService::preview`], and [`MarketService::leave_history`] goes back.
//! The design rules:
//!
//! * **Fetch, then commit.** `preview` publishes nothing, so a time the
//!   provider cannot serve leaves the service exactly as it was; `enter` does
//!   no I/O, so the switch itself cannot fail half-way.
//! * **One atomic mode.** The history chain is a single
//!   [`ArcSwapOption`]; [`MarketService::ladder`] is it when set and the live
//!   chain otherwise, and every fetch — the refresh, the listing, a chain —
//!   goes through `ladder()`.
//! * **An epoch per switch.** Every enter and leave bumps a counter. A fetch
//!   that began under one epoch and finishes under another (a live refresh
//!   still on the wire when the user travels) publishes nothing, persists
//!   nothing, caches nothing and records no error: its answer is about a
//!   moment the screen is no longer showing.
//! * **The past is never persisted.** The disk cache is the next cold
//!   start's market, and a historical snapshot written there would come back
//!   tomorrow labelled as the last live one. In history mode it is never
//!   written, and the loop does not fetch on its timer (the market at `T`
//!   cannot change) — but an explicit [`MarketService::request_refresh`]
//!   still fetches, through the history chain, because a book or model edit
//!   at `T` needs its new contracts quoted at `T`.
//! * **Provider health stays live.** The Data health card describes the
//!   providers the app will go back to, not the archive it is reading.
//!
//! # Changing symbol
//!
//! The service quotes one underlying *group* at a time: SPX (with XSP), or
//! one stock. [`MarketService::switch_underlying`] changes it in place under
//! the rules above — the caller fetches first
//! ([`MarketService::preview_underlying`]), the switch itself cannot fail, and
//! the epoch bump discards whatever the old symbol still had on the wire. The
//! live snapshot being left is *retained*, so switching back shows a market at
//! once and refreshes it; a historical one never is.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use arc_swap::{ArcSwap, ArcSwapOption};
use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use tokio::sync::watch;
use tokio::time::Instant;
use wingspan_core::calendar::is_trading_day;
use wingspan_core::contract::{index_proxy, OptionContract, Right, DEFAULT_UNDERLYING};
use wingspan_core::market::{MarketSnapshot, OptionQuote};
use wingspan_pricing::forward::calibration_candidates;
use wingspan_pricing::{ForwardCurve, PositionLeg, PricingParams, PricingWarning, ACT_365};

use crate::cache::CachedSnapshot;
use crate::chain::{
    chain_window, market_date, with_proxies, ChainScope, FallbackChain, SnapshotRequest,
    DEFAULT_STRIKE_INCREMENT,
};
use crate::clock::{system_clock, Clock};
use crate::error::{MarketDataError, Result};
use crate::source::{ChainExpiry, DayRange, ProviderHealth};

/// How long a fetched list of expirations is served before it is re-fetched.
/// The list changes once a day at most; a quarter of an hour keeps a session
/// that runs past midnight honest without spending Schwab's request budget.
pub const EXPIRATIONS_TTL: Duration = Duration::from_mins(15);

/// How many expiries' chains are kept in memory at once. The Model tab shows
/// at most six sections; two more absorb flipping back and forth.
pub const MAX_CACHED_CHAINS: usize = 8;

/// How many symbols' live snapshots are kept for switching back to.
pub const MAX_RETAINED: usize = 16;

/// The listed expirations, and where they came from.
#[derive(Debug, Clone, PartialEq)]
pub struct ChainListing {
    /// When this list was fetched (a cached answer keeps its fetch time).
    pub as_of: DateTime<Utc>,
    /// The provider that answered.
    pub source: String,
    /// True when a re-fetch failed and this is the previous answer.
    pub stale: bool,
    /// Every rung skipped or failed on the way, one sentence each — plus, when
    /// `stale`, the failure that made it stale.
    pub degraded: Vec<String>,
    /// Sorted by `(expiry, root)`, unexpired only.
    pub expirations: Vec<ChainExpiry>,
}

impl ChainListing {
    /// The listed expiration for `(expiry, root)` — how a request naming only
    /// those two finds its settlement and kind, and how an unlisted one is
    /// told apart from a provider failure.
    #[must_use]
    pub fn find(&self, expiry: NaiveDate, root: &str) -> Option<&ChainExpiry> {
        self.expirations
            .iter()
            .find(|e| e.expiry == expiry && e.root == root)
    }
}

/// Every quote of one expiration, and where they came from.
#[derive(Debug, Clone, PartialEq)]
pub struct ChainQuotes {
    /// When these quotes were fetched (each quote also carries its own).
    pub as_of: DateTime<Utc>,
    pub source: String,
    /// True when a re-fetch failed and these are the previous quotes.
    pub stale: bool,
    pub degraded: Vec<String>,
    pub expiry: ChainExpiry,
    /// What the providers were asked for. `All` holds every strike they list;
    /// `Near` holds at least the window around spot — the whole expiry from a
    /// provider that answers one call with it, but a per-symbol provider
    /// stops at the window, so only an `All` answer can stand in for one.
    pub scope: ChainScope,
    /// Sorted by contract, one per contract, all of `expiry`.
    pub quotes: Vec<OptionQuote>,
}

/// Near-the-money quotes of a few expirations ([`MarketService::atm_quotes`]).
#[derive(Debug, Clone, PartialEq)]
pub struct AtmQuotes {
    /// When these quotes were fetched (each quote also carries its own).
    pub as_of: DateTime<Utc>,
    pub source: String,
    /// The candidates the provider lists, in no particular order.
    pub quotes: Vec<OptionQuote>,
}

/// A product and the expirations quoted for it.
type AtmKey = (String, Vec<ChainExpiry>);

/// One product's day range as the rung `source` gave it, `None` included: a
/// plan that refuses it is asked once a cadence, not once a render.
#[derive(Debug)]
struct CachedRange {
    source: String,
    range: Option<DayRange>,
}

/// One in-memory answer and when it was fetched. `Instant`, not the injected
/// wall clock: a TTL is a duration, and a monotonic one cannot be fooled by a
/// clock change into serving a day-old chain as fresh.
#[derive(Debug)]
struct Fetched<T> {
    at: Instant,
    value: T,
}

/// One cached chain, with the strike window its providers were asked for
/// (`None`: the whole expiry — an `All` request, or no spot yet).
#[derive(Debug)]
struct CachedChain {
    /// The product asked for (`SPX`, `XSP`, `AAPL`).
    product: String,
    quotes: ChainQuotes,
    window: Option<(Decimal, Decimal)>,
}

/// Cadence and pricing knobs for the refresh loop (`[market]`, `[pricing]`).
#[derive(Debug, Clone)]
pub struct RefreshConfig {
    /// The group the service starts on; [`MarketService::underlying`] is the
    /// one it is on now.
    pub underlying: String,
    /// `[market] refresh_secs_open`.
    pub refresh_open: Duration,
    /// `[market] refresh_secs_closed`.
    pub refresh_closed: Duration,
    /// SPX's strike grid for the ATM calibration pairs (other groups' grids
    /// are not known, so candidates are tried); `None` disables both.
    pub strike_increment: Option<Decimal>,
    /// Calibrate per-expiry forwards by put-call parity before publishing.
    pub calibrate_forwards: bool,
    /// `[market] pause_when_hidden` — whether the shell that owns the window
    /// may stop fetching while nobody can see the answer.
    ///
    /// Data, not policy: this crate never reads it. The desktop shell asks
    /// for it and calls [`MarketService::set_paused`] on visibility changes,
    /// because only the shell knows whether there is a window at all.
    pub pause_when_hidden: bool,
    pub pricing: PricingParams,
}

impl Default for RefreshConfig {
    fn default() -> Self {
        Self {
            underlying: DEFAULT_UNDERLYING.to_string(),
            refresh_open: Duration::from_secs(15),
            refresh_closed: Duration::from_secs(300),
            strike_increment: Some(DEFAULT_STRIKE_INCREMENT),
            calibrate_forwards: true,
            pause_when_hidden: false,
            pricing: PricingParams::default(),
        }
    }
}

/// Floor for [`MarketService::refresh_deadline`].
pub const MIN_REFRESH_DEADLINE: Duration = Duration::from_secs(30);
/// Ceiling for it — the closed-market cadence is five minutes, and a refresh
/// that has run that long is stuck rather than slow.
pub const MAX_REFRESH_DEADLINE: Duration = Duration::from_secs(300);

/// How often the wait between refreshes looks at the wall clock.
///
/// Short enough that a resume from suspend is noticed within seconds (R10),
/// long enough that an idle application wakes twelve times a minute rather
/// than continuously.
const DRIFT_CHECK_SLICE: Duration = Duration::from_secs(5);

/// Everything [`MarketService::switch_underlying`] installs, resolved
/// beforehand.
#[derive(Debug, Clone)]
pub struct UnderlyingSwitch {
    /// The group to switch to: `SPX` (never `XSP`), or a stock.
    pub underlying: String,
    /// That group's contracts in the book.
    pub book: Vec<OptionContract>,
    /// Its market: a [retained](MarketService::retained) snapshot or a
    /// [preview](MarketService::preview_underlying).
    pub snapshot: MarketSnapshot,
    /// The history chain `snapshot` was resolved through, while travelling;
    /// `None` for a live switch.
    pub history: Option<Arc<FallbackChain>>,
}

/// What one fetch began with, read together under the switch lock.
struct Began {
    epoch: u64,
    ladder: Arc<FallbackChain>,
    underlying: String,
}

/// Owns the current [`MarketSnapshot`] and the task that keeps it current.
#[derive(Debug)]
pub struct MarketService {
    chain: Arc<FallbackChain>,
    cache: Option<Arc<CachedSnapshot>>,
    config: RefreshConfig,
    clock: Arc<dyn Clock>,
    /// The active group. Changed only under `publish`, with the epoch.
    underlying: ArcSwap<String>,
    universe: ArcSwap<Vec<OptionContract>>,
    /// Contracts quoted on top of the book — the Model tab's modeled legs.
    extra: ArcSwap<Vec<OptionContract>>,
    current: ArcSwapOption<MarketSnapshot>,
    last_error: ArcSwapOption<String>,
    tx: watch::Sender<Option<Arc<MarketSnapshot>>>,
    /// Nudges the refresh loop out of its sleep — see
    /// [`MarketService::request_refresh`].
    wake: Arc<tokio::sync::Notify>,
    /// Set while the shell knows nothing can see the answer; the loop still
    /// runs and still wakes, it just does not fetch.
    paused: AtomicBool,
    /// The last listing of expirations, by product. A `std` mutex, never held
    /// across an await: the fetch happens unlocked and the answer is stored
    /// after.
    expirations_cache: Mutex<BTreeMap<String, Fetched<ChainListing>>>,
    /// The last [`MAX_CACHED_CHAINS`] chains, oldest first.
    chain_cache: Mutex<VecDeque<Fetched<CachedChain>>>,
    /// The last day range, by product.
    range_cache: Mutex<BTreeMap<String, Fetched<CachedRange>>>,
    /// The ATM quotes younger than one cadence, by product and expirations.
    atm_cache: Mutex<BTreeMap<AtmKey, Fetched<AtmQuotes>>>,
    /// The chain pinned at the travelled-to instant, while travelling — the
    /// whole of history mode in one atomic value (see the module docs).
    history: ArcSwapOption<FallbackChain>,
    /// The live snapshot that was current when history mode was entered,
    /// republished on the way back so the screen is never empty while the
    /// first live fetch is on the wire.
    live_stash: Mutex<Option<Arc<MarketSnapshot>>>,
    /// The live snapshots of the groups switched away from, oldest first.
    retained: Mutex<VecDeque<Arc<MarketSnapshot>>>,
    /// Bumped on every enter, leave and change of symbol; a fetch that straddles a bump is
    /// discarded.
    epoch: AtomicU64,
    /// Serialises "is this fetch still current? then publish it" against
    /// the mode switches, so neither can interleave with the other. A `std`
    /// mutex, never held across an await.
    publish: Mutex<()>,
}

/// Why the refresh loop's wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wake {
    /// Someone called [`MarketService::request_refresh`] (or this is the
    /// loop's first turn).
    Requested,
    /// The cadence elapsed.
    Elapsed,
    /// The wall clock jumped — a resume from suspend.
    ClockJump,
}

impl MarketService {
    #[must_use]
    pub fn new(chain: Arc<FallbackChain>, config: RefreshConfig) -> Self {
        let (tx, _rx) = watch::channel(None);
        Self {
            chain,
            cache: None,
            underlying: ArcSwap::from_pointee(config.underlying.clone()),
            config,
            clock: system_clock(),
            universe: ArcSwap::from_pointee(Vec::new()),
            extra: ArcSwap::from_pointee(Vec::new()),
            current: ArcSwapOption::empty(),
            last_error: ArcSwapOption::empty(),
            tx,
            wake: Arc::new(tokio::sync::Notify::new()),
            paused: AtomicBool::new(false),
            expirations_cache: Mutex::new(BTreeMap::new()),
            chain_cache: Mutex::new(VecDeque::new()),
            range_cache: Mutex::new(BTreeMap::new()),
            atm_cache: Mutex::new(BTreeMap::new()),
            history: ArcSwapOption::empty(),
            live_stash: Mutex::new(None),
            retained: Mutex::new(VecDeque::new()),
            epoch: AtomicU64::new(0),
            publish: Mutex::new(()),
        }
    }

    /// Persist every good snapshot here, and seed the current one from it so a
    /// cold start has a market before the first fetch returns. The cache is
    /// pointed at the service's group first, so a start on AAPL is seeded from
    /// AAPL's file.
    ///
    /// The seed is relabelled on the way in — both sources become
    /// [`provider::CACHE`] and the cache's own health sentence is appended to
    /// `degraded` — so it is indistinguishable from the snapshot the `cache`
    /// rung would have published had the ladder served it. Without that, a
    /// cold start whose first refresh fails (an expired token, a ladder with
    /// no `cache` rung) would leave day-old quotes on screen still labelled
    /// `LIVE · Schwab` with no reasons at all. `as_of` keeps the stored
    /// timestamp, which is what makes the age honest; and because the sources
    /// now say `cache`, [`CachedSnapshot::should_store`] refuses to write the
    /// seed back to disk as fresh.
    #[must_use]
    pub fn with_cache(mut self, cache: Arc<CachedSnapshot>) -> Self {
        cache.select(&self.config.underlying);
        if let Some(seed) = cache.replay(&self.config.underlying) {
            let seed = Arc::new(seed);
            self.current.store(Some(seed.clone()));
            let _ = self.tx.send(Some(seed));
        }
        self.cache = Some(cache);
        self
    }

    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Tell the loop which contracts to quote — the union of every leg in the
    /// book, refreshed whenever the trades directory changes. Leaves the
    /// [extra universe](MarketService::set_extra_universe) alone.
    ///
    /// Stored [with its proxies](with_proxies): an XSP leg is quoted under its
    /// own symbol *and* as the SPXW contract ten times its strike, which is
    /// what prices it when no provider has the XSP quote.
    pub fn set_universe(&self, contracts: Vec<OptionContract>) {
        self.universe.store(Arc::new(with_proxies(contracts)));
    }

    #[must_use]
    pub fn universe(&self) -> Arc<Vec<OptionContract>> {
        self.universe.load_full()
    }

    /// Replace the contracts quoted *on top of* the book — the Model tab's
    /// modeled legs, so each is priced off its own quote rather than a
    /// neighbour's vol. An empty list clears them. Takes effect at the next
    /// refresh; a caller that needs the quotes now runs one itself.
    ///
    /// Separate from [`MarketService::set_universe`] because the two change
    /// for unrelated reasons: a trades reload must not drop the model, and a
    /// model edit must not drop the book.
    ///
    /// Stored with proxies, like [`MarketService::set_universe`].
    pub fn set_extra_universe(&self, contracts: Vec<OptionContract>) {
        self.extra.store(Arc::new(with_proxies(contracts)));
    }

    #[must_use]
    pub fn extra_universe(&self) -> Arc<Vec<OptionContract>> {
        self.extra.load_full()
    }

    /// The active group: `SPX`, or a stock.
    #[must_use]
    pub fn underlying(&self) -> String {
        (*self.underlying.load_full()).clone()
    }

    /// The last **live** snapshot of `underlying` this session: the one a
    /// switch away from it left behind or, for the active group, the one on
    /// screen (while travelling, the one going back to Live would show). It is
    /// as old as its `as_of` says; a caller that shows it asks for a refresh.
    #[must_use]
    pub fn retained(&self, underlying: &str) -> Option<Arc<MarketSnapshot>> {
        let _switching = lock(&self.publish);
        if **self.underlying.load() == underlying {
            return self.outgoing_live();
        }
        lock(&self.retained)
            .iter()
            .find(|s| s.spot.symbol == underlying)
            .cloned()
    }

    /// `underlying`'s last-good snapshot on disk, labelled as one
    /// ([`CachedSnapshot::replay`]) — what a switch falls back on when no
    /// provider answers. The cache goes on serving the active group.
    #[must_use]
    pub fn cached(&self, underlying: &str) -> Option<MarketSnapshot> {
        self.cache.as_ref()?.replay(underlying)
    }

    /// The live snapshot of the active group: the current one, or the stash
    /// while travelling. The caller holds the switch lock.
    fn outgoing_live(&self) -> Option<Arc<MarketSnapshot>> {
        let live = if self.in_history() {
            lock(&self.live_stash).clone()
        } else {
            self.current.load_full()
        };
        live.filter(|s| s.spot.symbol == **self.underlying.load())
    }

    /// Today's date in market time, by the injected clock — what a chain's
    /// `dte` counts from. In history mode, the travelled-to instant's date.
    #[must_use]
    pub fn market_date(&self) -> NaiveDate {
        let ladder = self.ladder();
        market_date(ladder.calendar(), self.now_for(&ladder))
    }

    /// The instant a fetch through `ladder` is as of: the injected clock for
    /// the live chain (exactly as before history mode existed), the pinned
    /// instant for a historical one.
    fn now_for(&self, ladder: &FallbackChain) -> DateTime<Utc> {
        if ladder.is_historical() {
            ladder.now()
        } else {
            self.clock.now()
        }
    }

    /// The chain every fetch goes through: the history chain while
    /// travelling, the live one otherwise.
    #[must_use]
    pub fn ladder(&self) -> Arc<FallbackChain> {
        self.history
            .load_full()
            .unwrap_or_else(|| Arc::clone(&self.chain))
    }

    /// The live chain, whatever the mode: what a live
    /// [`MarketService::preview_underlying`] resolves through.
    #[must_use]
    pub fn live_chain(&self) -> Arc<FallbackChain> {
        Arc::clone(&self.chain)
    }

    /// The history chain, while travelling.
    #[must_use]
    pub fn history_chain(&self) -> Option<Arc<FallbackChain>> {
        self.history.load_full()
    }

    /// Whether the service is answering for a past instant.
    #[must_use]
    pub fn in_history(&self) -> bool {
        self.history.load().is_some()
    }

    /// The mode-switch counter (see the module docs). Exposed so a caller
    /// can tell whether a switch happened across one of its own awaits.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    /// The epoch, the ladder and the symbol of *one* mode, read together: a
    /// fetch that began with these and finds the epoch unchanged at the end
    /// went through the chain, and asked about the symbol, the screen is
    /// showing.
    fn begin_fetch(&self) -> Began {
        let _switching = lock(&self.publish);
        Began {
            epoch: self.epoch(),
            ladder: self.ladder(),
            underlying: self.underlying(),
        }
    }

    /// Resolve a snapshot through `chain` for `book_contracts` (with their
    /// proxies, exactly as [`MarketService::set_universe`] stores them) plus
    /// the current [extra universe](MarketService::set_extra_universe) on the
    /// active group, calibrating forwards like a refresh — and publish
    /// **nothing**.
    ///
    /// The "fetch" half of a time-travel switch: if this fails, nothing
    /// about the service has changed; if it succeeds the caller commits it
    /// with [`MarketService::enter_history`].
    pub async fn preview(
        &self,
        chain: &FallbackChain,
        book_contracts: Vec<OptionContract>,
    ) -> Result<MarketSnapshot> {
        let (underlying, contracts) = {
            let _switching = lock(&self.publish);
            let mut contracts = book_contracts;
            contracts.extend(self.extra.load_full().iter().cloned());
            (self.underlying(), contracts)
        };
        self.resolve(chain, underlying, contracts).await
    }

    /// [`MarketService::preview`] for another group: `book` is that group's
    /// contracts, and the active group's extras are not in it. Publishes
    /// nothing, stores nothing, and fails when `chain` has no price for
    /// `underlying` — the check that catches a mistyped symbol.
    pub async fn preview_underlying(
        &self,
        chain: &FallbackChain,
        underlying: &str,
        book: Vec<OptionContract>,
    ) -> Result<MarketSnapshot> {
        self.resolve(chain, underlying.to_string(), book).await
    }

    /// One calibrated snapshot of `contracts` and their proxies.
    async fn resolve(
        &self,
        chain: &FallbackChain,
        underlying: String,
        contracts: Vec<OptionContract>,
    ) -> Result<MarketSnapshot> {
        let request = SnapshotRequest {
            underlying,
            contracts: with_proxies(contracts),
            strike_increment: self.config.strike_increment,
        };
        let mut snapshot = chain.snapshot(&request).await?;
        if self.config.calibrate_forwards {
            calibrate(&mut snapshot, &self.config.pricing);
        }
        Ok(snapshot)
    }

    /// Change the active group in one step: symbol, universe, snapshot and
    /// (while travelling) history chain, under the switch lock. Nothing here
    /// can fail — everything was resolved beforehand — and the only file
    /// touched is the best-effort read of the new symbol's disk cache.
    ///
    /// The live snapshot being left is [retained](MarketService::retained),
    /// the extra universe is emptied (modeled legs belong to a symbol), the
    /// chain caches and `last_error` are cleared, and the epoch is bumped, so
    /// a fetch of the old symbol still on the wire is discarded.
    ///
    /// The mode follows `to.history`: `Some` while travelling, `None` for the
    /// live market. When travelling, what [`MarketService::leave_history`]
    /// will show becomes the new group's own retained snapshot, or nothing —
    /// never the symbol being left. Asks for no refresh: a live caller does
    /// that itself once its own state is published.
    pub fn switch_underlying(&self, to: UnderlyingSwitch) {
        let snapshot = Arc::new(to.snapshot);
        let universe = Arc::new(with_proxies(to.book));
        let _switching = lock(&self.publish);
        let incoming = {
            let mut retained = lock(&self.retained);
            // The arriving symbol's own is `current` or the stash from here
            // on, so it leaves the shelf — before anything is evicted for the
            // one going on it.
            let kept = retained
                .iter()
                .position(|s| s.spot.symbol == to.underlying)
                .and_then(|i| retained.remove(i));
            match self.outgoing_live() {
                Some(live) if live.spot.symbol == to.underlying => Some(live),
                Some(live) => {
                    retained.retain(|s| s.spot.symbol != live.spot.symbol);
                    retained.push_back(live);
                    while retained.len() > MAX_RETAINED {
                        retained.pop_front();
                    }
                    kept
                }
                None => kept,
            }
        };
        *lock(&self.live_stash) = incoming.filter(|_| to.history.is_some());
        if let Some(cache) = &self.cache {
            cache.select(&to.underlying);
        }
        self.underlying.store(Arc::new(to.underlying));
        self.universe.store(universe);
        self.extra.store(Arc::new(Vec::new()));
        self.history.store(to.history);
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.clear_chain_caches();
        self.last_error.store(None);
        self.current.store(Some(snapshot.clone()));
        let _ = self.tx.send(Some(snapshot));
    }

    /// Switch to history mode: every fetch now goes through `chain` (pinned
    /// at the travelled-to instant), and `snapshot` — resolved through it by
    /// [`MarketService::preview`] — is published as current and on the
    /// watch channel. No I/O, so it cannot fail.
    ///
    /// The first entry stashes the live snapshot for
    /// [`MarketService::leave_history`]; moving from one past instant to
    /// another keeps that stash. The chain and listing caches are emptied
    /// (they belong to the other instant), `last_error` is cleared, and the
    /// epoch is bumped so a fetch still on the wire is discarded.
    ///
    /// `book_contracts` — the book universe `snapshot` was previewed for —
    /// becomes the universe (as [`MarketService::set_universe`] stores it)
    /// under the same switch lock as the chain and the epoch. A refresh reads
    /// the universe *after* [`MarketService::begin_fetch`], so were the caller
    /// to set it afterwards, a refresh that began in between would carry the
    /// new epoch and the history chain but quote the previous mode's book:
    /// it would not be discarded, and would replace the complete preview with
    /// a snapshot missing every contract only the as-of book holds — and in
    /// history mode no timer refresh would ever repair it.
    pub fn enter_history(
        &self,
        chain: Arc<FallbackChain>,
        snapshot: MarketSnapshot,
        book_contracts: Vec<OptionContract>,
    ) {
        let snapshot = Arc::new(snapshot);
        let universe = Arc::new(with_proxies(book_contracts));
        let _switching = lock(&self.publish);
        if self.history.load().is_none() {
            *lock(&self.live_stash) = self.current.load_full();
        }
        self.universe.store(universe);
        self.history.store(Some(chain));
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.clear_chain_caches();
        self.last_error.store(None);
        self.current.store(Some(snapshot.clone()));
        // Under the switch lock, like every publish. A closed receiver is
        // normal (nobody is listening yet).
        let _ = self.tx.send(Some(snapshot));
    }

    /// Leave history mode: the live chain answers again, the stashed live
    /// snapshot is republished at once (so the screen is never empty while
    /// the first live fetch runs), and the refresh loop is woken for that
    /// fetch. A no-op when not in history mode.
    ///
    /// With no stash — history was entered before any live snapshot existed
    /// — the current snapshot is cleared rather than leaving a historical one
    /// on screen under a live label.
    pub fn leave_history(&self) {
        {
            let _switching = lock(&self.publish);
            if self.history.swap(None).is_none() {
                return;
            }
            self.epoch.fetch_add(1, Ordering::SeqCst);
            self.clear_chain_caches();
            self.last_error.store(None);
            let live = lock(&self.live_stash).take();
            self.current.store(live.clone());
            let _ = self.tx.send(live);
        }
        self.request_refresh();
    }

    /// Forget every cached listing, chain, day range and ATM quote — they belong to the mode (and
    /// the instant) being left.
    fn clear_chain_caches(&self) {
        lock(&self.expirations_cache).clear();
        lock(&self.chain_cache).clear();
        lock(&self.range_cache).clear();
        lock(&self.atm_cache).clear();
    }

    /// The snapshot a Tauri command reads. `None` only before the first
    /// success on a machine with no cache file.
    #[must_use]
    pub fn current(&self) -> Option<Arc<MarketSnapshot>> {
        self.current.load_full()
    }

    /// The current snapshot together with the instant it answers for when it
    /// is historical (`None` for a live one) — read as **one** value, under
    /// the switch lock every publish and every enter/leave takes.
    ///
    /// In history mode only snapshots resolved through the history chain are
    /// ever published (a fetch that straddles a switch is discarded), and
    /// leaving replaces the historical snapshot under the same lock; so the
    /// pair can never be a historical snapshot with a live answer, or one
    /// instant's snapshot with another instant's — which a caller reading the
    /// snapshot here and the instant from a clock could see mid-switch.
    #[must_use]
    pub fn current_as_of(&self) -> Option<(Arc<MarketSnapshot>, Option<DateTime<Utc>>)> {
        let _switching = lock(&self.publish);
        let snapshot = self.current.load_full()?;
        let at = self.history.load().as_ref().map(|chain| chain.now());
        Some((snapshot, at))
    }

    /// Receiver for `market` snapshot updates — the event pump forwards them
    /// to the webview. Fires on every successful refresh.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<Option<Arc<MarketSnapshot>>> {
        self.tx.subscribe()
    }

    /// Why the last refresh produced nothing, if it did not.
    #[must_use]
    pub fn last_error(&self) -> Option<Arc<String>> {
        self.last_error.load_full()
    }

    #[must_use]
    pub fn provider_health(&self) -> Vec<ProviderHealth> {
        self.chain.provider_health()
    }

    #[must_use]
    pub fn market_open(&self) -> bool {
        self.chain.calendar().is_open(self.clock.now())
    }

    /// Fast in the session, slow outside it.
    #[must_use]
    pub fn refresh_interval(&self) -> Duration {
        self.chain.calendar().refresh_interval(
            self.clock.now(),
            self.config.refresh_open,
            self.config.refresh_closed,
        )
    }

    /// What the next refresh quotes: the active group's universe and the
    /// extras, sorted, each contract once — an XSP leg and its SPXW proxy
    /// both, and one entry for a proxy the book also holds.
    #[must_use]
    pub fn request(&self) -> SnapshotRequest {
        let _switching = lock(&self.publish);
        let mut contracts = (*self.universe.load_full()).clone();
        contracts.extend(self.extra.load_full().iter().cloned());
        contracts.sort();
        contracts.dedup();
        SnapshotRequest {
            underlying: self.underlying(),
            contracts,
            strike_increment: self.config.strike_increment,
        }
    }

    /// [`MarketService::expirations_of`] the active group's base underlying.
    pub async fn expirations(&self) -> Result<ChainListing> {
        self.expirations_of(&self.underlying()).await
    }

    /// The listed expirations of one product: the active group (`SPX`,
    /// `AAPL`) or a product of it (`XSP`, from its own listing — an error,
    /// not an SPX list, when no provider has one).
    ///
    /// Served from memory (per product) for [`EXPIRATIONS_TTL`]; past that the option ladder
    /// is walked again. When that re-fetch fails the previous answer is served
    /// with `stale: true` and the failure's sentences appended to `degraded`
    /// (expirations that have since passed are dropped from it). With nothing
    /// to fall back on, the error is
    /// [`MarketDataError::AllSourcesFailed`]
    /// carrying one sentence per rung.
    pub async fn expirations_of(&self, product: &str) -> Result<ChainListing> {
        let Began { epoch, ladder, .. } = self.begin_fetch();
        let today = market_date(ladder.calendar(), self.now_for(&ladder));
        if let Some(listing) = self.cached_listing(product, Some(EXPIRATIONS_TTL)) {
            return Ok(without_expired(listing, today));
        }
        let (result, degraded) = ladder.resolve_expirations(product).await;
        match result {
            Ok((source, expirations)) => {
                let listing = ChainListing {
                    as_of: self.now_for(&ladder),
                    source: source.to_string(),
                    stale: false,
                    degraded,
                    expirations,
                };
                // Cached only if the mode is still the one it was fetched
                // in; the caller gets its answer either way.
                let _switching = lock(&self.publish);
                if self.epoch() == epoch {
                    lock(&self.expirations_cache).insert(
                        product.to_string(),
                        Fetched {
                            at: Instant::now(),
                            value: listing.clone(),
                        },
                    );
                }
                Ok(listing)
            }
            Err(err) => {
                tracing::warn!("listing the {product} option chain failed: {err}");
                match self.cached_listing(product, None) {
                    Some(mut listing) => {
                        listing.stale = true;
                        append_new(&mut listing.degraded, degraded);
                        Ok(without_expired(listing, today))
                    }
                    None => Err(err),
                }
            }
        }
    }

    /// [`MarketService::chain_of`] the active group's base underlying.
    pub async fn chain(&self, expiry: &ChainExpiry, scope: ChainScope) -> Result<ChainQuotes> {
        self.chain_of(&self.underlying(), expiry, scope).await
    }

    /// Every quote of one listed expiration of `product`, which is as for
    /// [`MarketService::expirations_of`]: an XSP chain is XSP's own quotes,
    /// windowed around XSP's level.
    ///
    /// Cached per product and `(expiry, root)` for one [`MarketService::refresh_interval`]
    /// — the same cadence the book is quoted at — and at most
    /// [`MAX_CACHED_CHAINS`] of them, the oldest fetched evicted first. With
    /// [`ChainScope::Near`] the strike window handed to the providers is
    /// [`chain_window`] around the current snapshot's spot (none before the
    /// first snapshot), stretched to take in every strike the book or the
    /// model holds in that expiry; with [`ChainScope::All`] there is no window
    /// and a per-symbol provider quotes every strike it lists. A cached `All`
    /// chain answers a `Near` request (it holds everything the window would),
    /// a cached `Near` chain never answers an `All` one. Nor does a cached
    /// `Near` chain whose window misses a strike the book or the model now
    /// holds in that expiry (a far-OTM leg modeled since): that one is
    /// refetched, with the window widened to take it in. Stale and error
    /// semantics are those of [`MarketService::expirations`].
    ///
    /// `expiry` is taken as given: telling an unlisted `(expiry, root)` from a
    /// provider failure is the caller's job, through
    /// [`ChainListing::find`].
    pub async fn chain_of(
        &self,
        product: &str,
        expiry: &ChainExpiry,
        scope: ChainScope,
    ) -> Result<ChainQuotes> {
        let Began { epoch, ladder, .. } = self.begin_fetch();
        if let Some(quotes) = self
            .cached_chain(product, expiry, scope, Some(self.refresh_interval()))
            .filter(|(_, window)| self.window_holds_every_strike(*window, expiry))
            .map(|(quotes, _)| quotes)
        {
            return Ok(quotes);
        }
        let window = match scope {
            ChainScope::All => None,
            ChainScope::Near => self
                .current()
                .and_then(|snapshot| chain_window(level_of(&snapshot, product)?))
                .map(|window| self.widened_to_hold(window, expiry)),
        };
        let (result, degraded) = ladder.resolve_chain(product, expiry, window).await;
        match result {
            Ok((source, quotes)) => {
                let fetched = ChainQuotes {
                    as_of: self.now_for(&ladder),
                    source: source.to_string(),
                    stale: false,
                    degraded,
                    expiry: expiry.clone(),
                    scope,
                    quotes,
                };
                let _switching = lock(&self.publish);
                if self.epoch() != epoch {
                    return Ok(fetched);
                }
                let mut cache = lock(&self.chain_cache);
                cache.retain(|f| !f.value.is_for(product, expiry));
                cache.push_back(Fetched {
                    at: Instant::now(),
                    value: CachedChain {
                        product: product.to_string(),
                        quotes: fetched.clone(),
                        window,
                    },
                });
                while cache.len() > MAX_CACHED_CHAINS {
                    cache.pop_front();
                }
                Ok(fetched)
            }
            Err(err) => {
                tracing::warn!(
                    "quoting the {} {} option chain failed: {err}",
                    expiry.root,
                    expiry.expiry
                );
                // Any scope: a windowed chain marked stale, with the sentence
                // that says why, beats no chain at all.
                match self.cached_chain(product, expiry, ChainScope::Near, None) {
                    Some((mut quotes, _)) => {
                        quotes.stale = true;
                        append_new(&mut quotes.degraded, degraded);
                        Ok(quotes)
                    }
                    None => Err(err),
                }
            }
        }
    }

    /// `product`'s open, high and low, from the rung the current snapshot's
    /// spot came from and no other (a lower rung's may be delayed, beside a
    /// real-time price, with nothing saying so).
    ///
    /// `None` for every reason there is none — never an error, never a health
    /// change, never a degraded sentence: no snapshot, a product that is not
    /// the snapshot's, a provider that has no day range or failed, and time
    /// travel, where today's high would be hindsight. While the market is open
    /// a range of an earlier session (what a provider still answers with
    /// before the day's first print) is `None` too; when it is closed the last
    /// session's is served, with its date.
    ///
    /// The answer, `None` included, is kept for one
    /// [`MarketService::refresh_interval`], or until another rung serves the
    /// spot.
    pub async fn day_range(&self, product: &str) -> Option<DayRange> {
        let Began { epoch, ladder, .. } = self.begin_fetch();
        if ladder.is_historical() {
            return None;
        }
        let snapshot = self.current()?;
        level_of(&snapshot, product)?;
        let from = snapshot.spot_source.as_str();
        let ttl = self.refresh_interval();
        let cached = lock(&self.range_cache)
            .get(product)
            .filter(|f| f.value.source == from && f.at.elapsed() < ttl)
            .map(|f| f.value.range.clone());
        let range = if let Some(range) = cached {
            range
        } else {
            let range = ladder.day_range(product, from).await;
            let _switching = lock(&self.publish);
            if self.epoch() != epoch {
                // The screen is on another symbol or instant by now.
                return None;
            }
            lock(&self.range_cache).insert(
                product.to_string(),
                Fetched {
                    at: Instant::now(),
                    value: CachedRange {
                        source: from.to_string(),
                        range: range.clone(),
                    },
                },
            );
            range
        };
        // Judged on every read: the bell may have rung since the fetch.
        let now = self.clock.now();
        let today = market_date(ladder.calendar(), now);
        let trading = ladder.calendar().is_open(now) && is_trading_day(today);
        range.filter(|r| !trading || r.session == today)
    }

    /// Calls and puts around the money of `product` in each of `expiries`,
    /// quoted through the option ladder: what an at-the-money vol is solved
    /// from. In history mode they are as of the travelled-to instant.
    ///
    /// The strikes are [`calibration_candidates`], which may not all be
    /// listed, and their greeks are shown nowhere; both are said to the
    /// ladder, so a missing one is not reported and none costs a greeks
    /// request. How the request went is not recorded in any provider's health
    /// either. Kept for one [`MarketService::refresh_interval`] per product
    /// and set of expirations.
    ///
    /// Errors when there is no level to centre the strikes on (no snapshot, or
    /// one about something else), when `expiries` is empty, and when no
    /// provider answers.
    pub async fn atm_quotes(&self, product: &str, expiries: &[ChainExpiry]) -> Result<AtmQuotes> {
        let Began { epoch, ladder, .. } = self.begin_fetch();
        let ttl = self.refresh_interval();
        let key = (product.to_string(), expiries.to_vec());
        if let Some(hit) = lock(&self.atm_cache)
            .get(&key)
            .filter(|f| f.at.elapsed() < ttl)
        {
            return Ok(hit.value.clone());
        }
        let level = self
            .current()
            .and_then(|snapshot| level_of(&snapshot, product));
        let legs: Vec<PositionLeg> = expiries
            .iter()
            .map(|expiry| {
                let contract = OptionContract {
                    underlying: product.to_string(),
                    root: expiry.root.clone(),
                    expiry: expiry.expiry,
                    settlement: expiry.settlement,
                    strike: level.unwrap_or_default(),
                    right: Right::Call,
                    multiplier: 100,
                };
                PositionLeg::new(contract, 1)
            })
            .collect();
        let candidates =
            calibration_candidates(&legs, level.and_then(|l| l.to_f64()).unwrap_or_default());
        if candidates.is_empty() {
            return Err(MarketDataError::AllSourcesFailed {
                capability: "option",
                reasons: vec![if expiries.is_empty() {
                    format!("no {product} expiration to quote")
                } else {
                    format!("no {product} level to pick strikes around")
                }],
            });
        }
        let asked: BTreeSet<OptionContract> = candidates.iter().cloned().collect();
        // No spot is passed on: the statement source reprices from the last
        // one it was told, which must stay the index's own.
        // An extra beside the market: how it went is not the providers' health.
        let (result, _) =
            crate::unrecorded::scope(ladder.resolve_quotes(&candidates, &asked, &asked, None))
                .await;
        let (source, mut quotes) = result?;
        quotes.retain(|q| asked.contains(&q.contract));
        let fetched = AtmQuotes {
            as_of: self.now_for(&ladder),
            source: source.to_string(),
            quotes,
        };
        let _switching = lock(&self.publish);
        if self.epoch() == epoch {
            let mut cache = lock(&self.atm_cache);
            cache.retain(|_, f| f.at.elapsed() < ttl);
            cache.insert(
                key,
                Fetched {
                    at: Instant::now(),
                    value: fetched.clone(),
                },
            );
        }
        Ok(fetched)
    }

    /// `window` stretched to take in every strike the book or the model holds
    /// in `expiry`.
    ///
    /// A provider that pays per symbol (tastytrade) quotes only inside the
    /// window, and a strike it leaves out has no chain row at all — so a tail
    /// hedge at 0.65 × spot would never show its held quantity in the Pos
    /// column, nor could a modeled leg out there be edited from the chain.
    /// The few strikes this adds cost a provider next to nothing; the
    /// whole-expiry providers ignore the window anyway.
    fn widened_to_hold(
        &self,
        (mut low, mut high): (Decimal, Decimal),
        expiry: &ChainExpiry,
    ) -> (Decimal, Decimal) {
        for strike in self.held_strikes(expiry) {
            low = low.min(strike);
            high = high.max(strike);
        }
        (low, high)
    }

    /// Every strike the book or the model holds in `expiry`.
    fn held_strikes(&self, expiry: &ChainExpiry) -> Vec<Decimal> {
        let universe = self.universe.load();
        let extra = self.extra.load();
        universe
            .iter()
            .chain(extra.iter())
            .filter(|contract| expiry.contains(contract))
            .map(|contract| contract.strike)
            .collect()
    }

    /// Whether a chain fetched with `window` has a row for every strike held
    /// or modeled in `expiry` now — the universe may have grown since.
    fn window_holds_every_strike(
        &self,
        window: Option<(Decimal, Decimal)>,
        expiry: &ChainExpiry,
    ) -> bool {
        window.is_none_or(|(low, high)| {
            self.held_strikes(expiry)
                .iter()
                .all(|strike| (low..=high).contains(strike))
        })
    }

    /// `product`'s cached listing, if there is one younger than `max_age` (any age
    /// when `None`).
    fn cached_listing(&self, product: &str, max_age: Option<Duration>) -> Option<ChainListing> {
        lock(&self.expirations_cache)
            .get(product)
            .filter(|f| max_age.is_none_or(|ttl| f.at.elapsed() < ttl))
            .map(|f| f.value.clone())
    }

    /// `product`'s cached chain for `expiry`'s `(expiry, root)` that can answer a
    /// `scope` request — any for `Near`, only a whole one for `All` — with the
    /// same age rule as [`MarketService::cached_listing`], and the window it
    /// was fetched with.
    fn cached_chain(
        &self,
        product: &str,
        expiry: &ChainExpiry,
        scope: ChainScope,
        max_age: Option<Duration>,
    ) -> Option<(ChainQuotes, Option<(Decimal, Decimal)>)> {
        lock(&self.chain_cache)
            .iter()
            .find(|f| f.value.is_for(product, expiry))
            .filter(|f| scope == ChainScope::Near || f.value.quotes.scope == ChainScope::All)
            .filter(|f| max_age.is_none_or(|ttl| f.at.elapsed() < ttl))
            .map(|f| (f.value.quotes.clone(), f.value.window))
    }

    /// Ask the loop to refresh now rather than at its own next tick.
    ///
    /// Synchronous and runtime-free, so a CLI `AppState` (which has no refresh
    /// loop at all) can call it harmlessly. `notify_one` rather than
    /// `notify_waiters` on purpose: a nudge that arrives while the loop is
    /// mid-fetch is *stored* and consumed by the very next `notified()`, so a
    /// folder change during a refresh still gets a second one afterwards.
    pub fn request_refresh(&self) {
        self.wake.notify_one();
    }

    /// Stop fetching (but not looping) while nothing can see the answer.
    ///
    /// Un-pausing asks for a refresh immediately: whatever is on screen when
    /// the window comes back is by definition as old as the hidden spell.
    pub fn set_paused(&self, paused: bool) {
        let was = self.paused.swap(paused, Ordering::SeqCst);
        if was && !paused {
            self.request_refresh();
        }
    }

    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    /// Resolve the ladder once, calibrate, cache, publish.
    ///
    /// Through [`MarketService::ladder`]: the live chain, or in history mode
    /// the chain pinned at the travelled-to instant — whose answer is never
    /// written to the disk cache. A fetch that straddles a mode switch (see
    /// the module docs) publishes, persists and records nothing, and returns
    /// whatever is current instead (or, with nothing current, its own
    /// answer).
    pub async fn refresh_once(&self) -> Result<Arc<MarketSnapshot>> {
        let Began {
            epoch,
            ladder,
            underlying,
        } = self.begin_fetch();
        // Read after `begin_fetch`: a switch in between makes the epoch, and
        // so the whole fetch, stale.
        let request = SnapshotRequest {
            underlying,
            ..self.request()
        };
        // Read before the fetch: the contracts we are about to quote belong to
        // the book that is loaded *now*, and a clear during the fetch has to
        // stop the answer being written back to disk.
        let generation = self.cache.as_ref().map(|cache| cache.generation());
        let mut result = ladder.snapshot(&request).await;
        if let Ok(snapshot) = &mut result {
            if self.config.calibrate_forwards {
                calibrate(snapshot, &self.config.pricing);
            }
        }
        let _switching = lock(&self.publish);
        if self.epoch() != epoch {
            // Straddled a switch: about a moment no longer on screen.
            tracing::debug!(
                "discarding a market fetch that straddled a time-travel or symbol switch"
            );
            return match (self.current(), result) {
                (Some(current), _) => Ok(current),
                (None, Ok(snapshot)) => Ok(Arc::new(snapshot)),
                (None, Err(err)) => Err(err),
            };
        }
        match result {
            Err(err) => {
                let message = err.to_string();
                tracing::warn!("market refresh failed: {message}");
                self.last_error.store(Some(Arc::new(message)));
                Err(err)
            }
            Ok(snapshot) => {
                // The past is never persisted (see the module docs).
                if !ladder.is_historical() {
                    if let (Some(cache), Some(generation)) = (&self.cache, generation) {
                        if let Err(err) = cache.store_if_current(&snapshot, generation) {
                            tracing::warn!("could not persist the market snapshot: {err}");
                        }
                    }
                }
                let snapshot = Arc::new(snapshot);
                self.current.store(Some(snapshot.clone()));
                self.last_error.store(None);
                // Sent under the switch lock, so the watch channel can never
                // end on a different snapshot from `current`. A closed
                // receiver is normal (nobody is listening yet).
                let _ = self.tx.send(Some(snapshot.clone()));
                Ok(snapshot)
            }
        }
    }

    /// How long one refresh may take before the loop gives up on it.
    ///
    /// A few cadences, never less than [`MIN_REFRESH_DEADLINE`] and never more
    /// than [`MAX_REFRESH_DEADLINE`]: longer than any healthy fetch, and much
    /// shorter than the multi-minute stall a provider honouring `Retry-After`
    /// on every chunk can otherwise produce.
    #[must_use]
    pub fn refresh_deadline(&self) -> Duration {
        self.refresh_interval()
            .saturating_mul(4)
            .clamp(MIN_REFRESH_DEADLINE, MAX_REFRESH_DEADLINE)
    }

    /// One iteration of the loop: bounded in time, and surviving a panic.
    ///
    /// Both failures are otherwise completely silent. A stalled refresh leaves
    /// the UI on the previous snapshot with no event and no `last_error`;
    /// a panic ends the spawned task outright, and since nothing awaits it the
    /// market service would stay dead for the life of the process while every
    /// health surface went on reporting the last success.
    async fn refresh_supervised(self: &Arc<Self>) {
        let deadline = self.refresh_deadline();
        // A stall or a panic is reported only if it is still about the mode
        // on screen — the same straddle rule as `refresh_once`.
        let epoch = self.epoch();
        let this = Arc::clone(self);
        // Spawned rather than awaited directly so a panic comes back as a
        // `JoinError` instead of unwinding the loop; the handle aborts the
        // work if the loop itself is dropped.
        let mut task = RefreshHandle(tokio::spawn(async move {
            let _ = this.refresh_once().await;
        }));
        match tokio::time::timeout(deadline, &mut task.0).await {
            Ok(Err(err)) if err.is_panic() => {
                let reason = "market refresh panicked; the loop kept running".to_string();
                tracing::error!("{reason}");
                self.record_if_current(epoch, reason);
            }
            // Finished, or aborted because the loop is going away: either way
            // `refresh_once` has already recorded whatever there is to say.
            Ok(_) => {}
            Err(_) => {
                task.abort();
                let reason = format!(
                    "market refresh did not finish within {} s; starting a new one",
                    deadline.as_secs()
                );
                tracing::warn!("{reason}");
                self.record_if_current(epoch, reason);
            }
        }
    }

    /// Store `reason` as the last error unless a mode switch happened since
    /// `epoch`.
    fn record_if_current(&self, epoch: u64, reason: String) {
        let _switching = lock(&self.publish);
        if self.epoch() == epoch {
            self.last_error.store(Some(Arc::new(reason)));
        }
    }

    /// Start the background refresh loop. Dropping the handle stops it.
    ///
    /// The wait between iterations ends on whichever comes first: the cadence
    /// elapsing, someone calling [`MarketService::request_refresh`], or the
    /// wall clock jumping (see [`MarketService::wait_for_next_refresh`]).
    ///
    /// In history mode only a request fetches: the market at the travelled-to
    /// instant cannot change, so the cadence and a resume have nothing to
    /// fetch, but a book or model edit made there asks for its new contracts
    /// to be quoted at that instant.
    pub fn spawn(self: &Arc<Self>) -> RefreshHandle {
        let this = Arc::clone(self);
        RefreshHandle(tokio::spawn(async move {
            // The first turn fetches whatever the mode.
            let mut wake = Wake::Requested;
            loop {
                if !this.is_paused() && (wake == Wake::Requested || !this.in_history()) {
                    this.refresh_supervised().await;
                }
                wake = this.wait_for_next_refresh().await;
            }
        }))
    }

    /// Sleep one cadence — in slices, watching the wall clock.
    ///
    /// **R10, and why this is not one `sleep`.** `tokio::time::sleep` rides
    /// `CLOCK_MONOTONIC`, which does not advance while the machine is
    /// suspended: a laptop that closes its lid mid-sleep resumes with the
    /// whole remaining interval still to run, and the snapshot on screen is
    /// as old as the suspend was long. Comparing wall clocks *after* a single
    /// sleep can only ever report that, never shorten it. So the wait is a
    /// loop of short sleeps, and a wall-clock delta over the budget
    /// (`interval + 60 s`) **returns** — falling straight through to the
    /// refresh at the top of the caller's loop.
    ///
    /// Returning, rather than calling [`MarketService::request_refresh`], is
    /// the whole trick: this task is the one that would consume the permit,
    /// so asking itself for a refresh would leave a stored `Notify` permit
    /// that ends the *next* wait instantly — every resume costing two
    /// back-to-back chain fetches out of a Schwab budget of 120 requests a
    /// minute.
    ///
    /// The drift check reads [`Clock::wall`], not `now`: under time travel
    /// `now` is pinned and would never move however long the lid was shut.
    async fn wait_for_next_refresh(&self) -> Wake {
        let interval = self.refresh_interval();
        let started = tokio::time::Instant::now();
        let wall_before = self.clock.wall();
        let budget = chrono::Duration::from_std(interval)
            .unwrap_or_else(|_| chrono::Duration::seconds(300))
            + chrono::Duration::seconds(60);
        loop {
            let remaining = interval.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Wake::Elapsed;
            }
            tokio::select! {
                () = tokio::time::sleep(remaining.min(DRIFT_CHECK_SLICE)) => {}
                () = self.wake.notified() => return Wake::Requested,
            }
            let elapsed = self.clock.wall().signed_duration_since(wall_before);
            if elapsed > budget {
                tracing::info!(
                    "the wall clock jumped {}s during a {}s wait; refreshing now",
                    elapsed.num_seconds(),
                    interval.as_secs()
                );
                return Wake::ClockJump;
            }
        }
    }
}

/// A cache mutex's contents, poisoned or not: every critical section here is
/// a plain clone or push that cannot leave the data half-written.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `product`'s own level in `snapshot`: the spot for the group itself, the
/// product's quoted level (else a tenth of the index) for XSP — `None` when
/// the snapshot is about something else.
fn level_of(snapshot: &MarketSnapshot, product: &str) -> Option<Decimal> {
    if snapshot.spot.symbol == product {
        return Some(snapshot.spot.last);
    }
    let (base, ratio) = index_proxy(product)?;
    if snapshot.spot.symbol != base {
        return None;
    }
    let quoted = snapshot.product_spots.iter().find(|s| s.symbol == product);
    Some(quoted.map_or_else(|| snapshot.spot.last / Decimal::from(ratio), |s| s.last))
}

impl CachedChain {
    fn is_for(&self, product: &str, expiry: &ChainExpiry) -> bool {
        self.product == product && same_expiry(&self.quotes.expiry, expiry)
    }
}

/// Whether two listed expirations are the same chain — `(expiry, root)`, the
/// identity the wire uses; settlement and kind follow from those.
fn same_expiry(a: &ChainExpiry, b: &ChainExpiry) -> bool {
    a.expiry == b.expiry && a.root == b.root
}

/// Append the sentences `degraded` does not already carry.
fn append_new(degraded: &mut Vec<String>, more: Vec<String>) {
    for line in more {
        if !degraded.contains(&line) {
            degraded.push(line);
        }
    }
}

/// A listing with the expirations before `today` dropped — a cached list may
/// have been fetched before midnight.
fn without_expired(mut listing: ChainListing, today: NaiveDate) -> ChainListing {
    listing.expirations.retain(|e| e.expiry >= today);
    listing
}

/// Aborts the refresh loop when dropped, so a test or a reload cannot leak it.
#[derive(Debug)]
pub struct RefreshHandle(tokio::task::JoinHandle<()>);

impl RefreshHandle {
    pub fn abort(&self) {
        self.0.abort();
    }
}

impl Drop for RefreshHandle {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Fill in `snapshot.forwards` from put-call parity, and say so if we could
/// not for some expiry.
fn calibrate(snapshot: &mut MarketSnapshot, params: &PricingParams) {
    let (curve, warnings) = ForwardCurve::calibrate(snapshot, params, &ACT_365);
    let Some(spot) = snapshot.spot.last.to_f64().filter(|s| *s > 0.0) else {
        // Returning quietly here is how a spot of zero reaches the dashboard
        // as empty forwards, a green pill and no reason at all.
        snapshot.degraded.push(format!(
            "{} reported a spot of {}, so no forwards could be calibrated",
            snapshot.spot_source, snapshot.spot.last
        ));
        return;
    };
    snapshot.forwards = curve.forwards_at(spot);
    let fallbacks = warnings
        .iter()
        .filter(|w| matches!(w, PricingWarning::ForwardFallback { .. }))
        .count();
    if fallbacks > 0 {
        snapshot.degraded.push(format!(
            "no ATM call/put pair for {fallbacks} expiry(ies); \
             their forwards use the configured rate and dividend yield"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chain::ProviderRegistry;
    use crate::clock::FixedClock;
    use crate::provider;
    use crate::testing::{contract, CountingSource, FailingSource};
    use crate::{FixtureConfig, FixtureSource};
    use chrono::{DateTime, TimeZone, Utc};
    use wingspan_core::contract::Right;

    fn clock_at(hour: u32) -> Arc<dyn Clock> {
        // 2026-08-31 is a Monday; 16:00 UTC == 12:00 New York.
        Arc::new(FixedClock(
            Utc.with_ymd_and_hms(2026, 8, 31, hour, 0, 0).unwrap(),
        ))
    }

    fn service_with(
        clock: &Arc<dyn Clock>,
        counting: &Arc<CountingSource>,
    ) -> (Arc<MarketService>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut registry = ProviderRegistry::new();
        registry.both(counting.clone());
        let chain = registry
            .chain(
                &[crate::testing::COUNTING.to_string()],
                &[crate::testing::COUNTING.to_string()],
            )
            .with_clock(clock.clone());
        let cache = Arc::new(CachedSnapshot::open(dir.path()).with_clock(clock.clone()));
        let service = MarketService::new(Arc::new(chain), RefreshConfig::default())
            .with_cache(cache)
            .with_clock(clock.clone());
        service.set_universe(vec![
            contract(7325, Right::Put),
            contract(8200, Right::Call),
        ]);
        (Arc::new(service), dir)
    }

    fn counting(clock: &Arc<dyn Clock>) -> Arc<CountingSource> {
        Arc::new(CountingSource::new(
            FixtureSource::new(FixtureConfig::default()).with_clock(clock.clone()),
        ))
    }

    #[tokio::test]
    async fn a_refresh_publishes_calibrates_and_persists() {
        let clock = clock_at(16);
        let source = counting(&clock);
        let (service, dir) = service_with(&clock, &source);
        let mut rx = service.subscribe();

        assert!(service.current().is_none());
        let snapshot = service.refresh_once().await.unwrap();

        // Published where the app reads it, and identical to what came back.
        assert_eq!(service.current().unwrap(), snapshot);
        assert!(service.last_error().is_none());
        // Forwards calibrated from the ATM pair the chain requested.
        assert_eq!(snapshot.forwards.len(), 1);
        let (expiry, forward) = snapshot.forwards.iter().next().unwrap();
        assert_eq!(*expiry, contract(7325, Right::Put).expiry);
        assert!(
            *forward > 7750.0,
            "a positive carry puts the forward above spot: {forward}"
        );
        assert!(
            !snapshot.degraded.iter().any(|d| d.contains("no ATM")),
            "{:?}",
            snapshot.degraded
        );
        // Broadcast to the watch channel the event pump forwards.
        assert!(rx.has_changed().unwrap());
        assert_eq!(rx.borrow_and_update().clone().unwrap(), snapshot);
        // Persisted for the next cold start.
        let cached = CachedSnapshot::open(dir.path()).snapshot().unwrap();
        assert_eq!(cached.spot, snapshot.spot);
        assert_eq!(source.spot_calls(), 1);
        assert_eq!(source.quote_calls(), 1);
        assert_eq!(
            source.observed_spots(),
            1,
            "quote sources are told the spot"
        );
    }

    /// A spot source that parks mid-fetch until the test lets it go, so a
    /// clear can land while a refresh is on the wire.
    #[derive(Debug)]
    struct GatedSource {
        inner: crate::fixture::FixtureSource,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl crate::source::SpotSource for GatedSource {
        fn name(&self) -> &'static str {
            crate::testing::COUNTING
        }

        async fn spot(&self, underlying: &str) -> Result<wingspan_core::market::UnderlyingQuote> {
            self.entered.notify_one();
            self.release.notified().await;
            self.inner.spot(underlying).await
        }

        fn health(&self) -> wingspan_core::market::Health {
            wingspan_core::market::Health::Ready
        }
    }

    #[async_trait::async_trait]
    impl crate::source::OptionQuoteSource for GatedSource {
        fn name(&self) -> &'static str {
            crate::testing::COUNTING
        }

        async fn quotes(
            &self,
            contracts: &[OptionContract],
        ) -> Result<Vec<wingspan_core::market::OptionQuote>> {
            self.inner.quotes(contracts).await
        }

        fn health(&self) -> wingspan_core::market::Health {
            wingspan_core::market::Health::Ready
        }

        async fn expirations(&self, underlying: &str) -> Result<Vec<ChainExpiry>> {
            self.entered.notify_one();
            self.release.notified().await;
            self.inner.expirations(underlying).await
        }
    }

    /// A seam no caller can see: the refresh loop runs on its own timer with
    /// the loaded book's contracts in hand, so a clear that lands while a
    /// fetch is in flight must not have the answer written back over the
    /// cache file it just deleted.
    #[tokio::test]
    async fn a_clear_during_a_fetch_does_not_let_the_refresh_put_the_cache_back() {
        let clock = clock_at(16);
        let dir = tempfile::tempdir().unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let mut registry = ProviderRegistry::new();
        registry.both(Arc::new(GatedSource {
            inner: FixtureSource::new(FixtureConfig::default()).with_clock(clock.clone()),
            entered: entered.clone(),
            release: release.clone(),
        }));
        let chain = registry
            .chain(
                &[crate::testing::COUNTING.to_string()],
                &[crate::testing::COUNTING.to_string()],
            )
            .with_clock(clock.clone());
        let cache = Arc::new(CachedSnapshot::open(dir.path()).with_clock(clock.clone()));
        let service = Arc::new(
            MarketService::new(Arc::new(chain), RefreshConfig::default())
                .with_cache(cache.clone())
                .with_clock(clock.clone()),
        );
        service.set_universe(vec![contract(7325, Right::Put)]);

        // A refresh that is already on the network...
        let refreshing = tokio::spawn({
            let service = service.clone();
            async move { service.refresh_once().await }
        });
        entered.notified().await;

        // ...while the user clears their trades folder. This is what `AppState::clear`
        // does to the very same `Arc<CachedSnapshot>`.
        cache.forget();
        assert!(!cache.path().exists());
        service.set_universe(Vec::new());

        release.notify_one();
        refreshing.await.unwrap().unwrap();

        assert!(
            !cache.path().exists(),
            "the in-flight refresh rewrote {} with the cleared book's contracts",
            cache.path().display()
        );
        assert!(cache.snapshot().is_none());
    }

    #[tokio::test]
    async fn a_cold_start_serves_the_cache_before_the_first_fetch() {
        let clock = clock_at(16);
        let dir = tempfile::tempdir().unwrap();
        let cache = CachedSnapshot::open(dir.path()).with_clock(clock.clone());
        let stored = crate::testing::sample_snapshot(clock.now() - chrono::Duration::hours(9));
        cache.store(&stored).unwrap();

        let mut registry = ProviderRegistry::new();
        registry.both(Arc::new(FailingSource::new(provider::SCHWAB, "no token")));
        let chain = registry
            .chain(
                &[provider::SCHWAB.to_string()],
                &[provider::SCHWAB.to_string()],
            )
            .with_clock(clock.clone());
        let service = MarketService::new(Arc::new(chain), RefreshConfig::default())
            .with_cache(Arc::new(
                CachedSnapshot::open(dir.path()).with_clock(clock.clone()),
            ))
            .with_clock(clock);
        // Seeded from disk...
        assert_eq!(service.current().unwrap().spot, stored.spot);
        // ...and a failed refresh leaves it in place, with a reason.
        let err = service.refresh_once().await.unwrap_err();
        assert!(
            err.to_string().contains("no spot source succeeded"),
            "{err}"
        );
        let seeded = service.current().unwrap();
        assert_eq!(seeded.spot, stored.spot);
        assert!(service.last_error().unwrap().contains("no token"));

        // And it is labelled as what it is — a nine-hour-old cached snapshot,
        // not whatever live provider originally produced it — so the status
        // pill cannot read `LIVE` off a stale seed. The timestamp is the
        // stored one, which is what makes the age honest.
        assert_eq!(seeded.spot_source, provider::CACHE);
        assert_eq!(seeded.option_source, provider::CACHE);
        assert_eq!(seeded.as_of, stored.as_of);
        assert!(
            seeded
                .degraded
                .iter()
                .any(|d| d.contains("cached snapshot from") && d.contains("9 h old")),
            "{:?}",
            seeded.degraded
        );
        // Relabelled means the seed can never be laundered back to disk as
        // fresh, either.
        assert!(!CachedSnapshot::should_store(&seeded));
    }

    #[tokio::test]
    async fn missing_atm_pairs_are_declared_on_the_snapshot() {
        let clock = clock_at(16);
        let source = counting(&clock);
        let dir = tempfile::tempdir().unwrap();
        let mut registry = ProviderRegistry::new();
        registry.both(source);
        let chain = registry
            .chain(
                &[crate::testing::COUNTING.to_string()],
                &[crate::testing::COUNTING.to_string()],
            )
            .with_clock(clock.clone());
        let service = MarketService::new(
            Arc::new(chain),
            RefreshConfig {
                // No calibration pairs requested: parity has nothing to work
                // with and the snapshot has to admit it.
                strike_increment: None,
                ..RefreshConfig::default()
            },
        )
        .with_cache(Arc::new(CachedSnapshot::open(dir.path())))
        .with_clock(clock);
        service.set_universe(vec![contract(7325, Right::Put)]);
        let snapshot = service.refresh_once().await.unwrap();
        assert!(snapshot.forwards.is_empty());
        assert!(
            snapshot
                .degraded
                .iter()
                .any(|d| d.contains("no ATM call/put pair for 1")),
            "{:?}",
            snapshot.degraded
        );
    }

    #[tokio::test]
    async fn the_cadence_follows_the_session() {
        let source = counting(&clock_at(16));
        let open = clock_at(16); // 12:00 New York
        let (service, _dir) = service_with(&open, &source);
        assert!(service.market_open());
        assert_eq!(service.refresh_interval(), Duration::from_secs(15));

        let closed = clock_at(23); // 19:00 New York
        let (service, _dir) = service_with(&closed, &source);
        assert!(!service.market_open());
        assert_eq!(service.refresh_interval(), Duration::from_secs(300));
    }

    #[tokio::test(start_paused = true)]
    async fn the_background_loop_keeps_refreshing_until_it_is_dropped() {
        let clock = clock_at(16);
        let source = counting(&clock);
        let (service, _dir) = service_with(&clock, &source);
        let handle = service.spawn();

        tokio::time::sleep(Duration::from_secs(46)).await;
        let during = source.spot_calls();
        assert!(during >= 3, "expected several refreshes, got {during}");

        drop(handle);
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(
            source.spot_calls(),
            during,
            "dropping the handle must stop the loop"
        );
    }

    /// A provider that never answers — the rate-limited rung that would
    /// otherwise sit on the loop for minutes.
    #[derive(Debug)]
    struct StallingSource;

    #[async_trait::async_trait]
    impl crate::source::SpotSource for StallingSource {
        fn name(&self) -> &'static str {
            provider::SCHWAB
        }

        async fn spot(&self, _underlying: &str) -> Result<wingspan_core::market::UnderlyingQuote> {
            std::future::pending().await
        }

        fn health(&self) -> wingspan_core::market::Health {
            wingspan_core::market::Health::Ready
        }
    }

    /// A provider that panics — the failure that used to retire the market
    /// service for the life of the process.
    #[derive(Debug)]
    struct PanickingSource;

    #[async_trait::async_trait]
    impl crate::source::SpotSource for PanickingSource {
        fn name(&self) -> &'static str {
            provider::SCHWAB
        }

        async fn spot(&self, _underlying: &str) -> Result<wingspan_core::market::UnderlyingQuote> {
            panic!("the provider blew up");
        }

        fn health(&self) -> wingspan_core::market::Health {
            wingspan_core::market::Health::Ready
        }
    }

    fn service_with_spot(
        clock: &Arc<dyn Clock>,
        source: Arc<dyn crate::source::SpotSource>,
    ) -> Arc<MarketService> {
        let mut registry = ProviderRegistry::new();
        registry.spot(source);
        let chain = registry
            .chain(&[provider::SCHWAB.to_string()], &[])
            .with_clock(clock.clone());
        Arc::new(
            MarketService::new(Arc::new(chain), RefreshConfig::default()).with_clock(clock.clone()),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn a_refresh_that_never_finishes_is_abandoned_with_a_reason() {
        let clock = clock_at(16);
        let service = service_with_spot(&clock, Arc::new(StallingSource));
        assert_eq!(service.refresh_deadline(), Duration::from_secs(60));

        service.refresh_supervised().await;

        let reason = service.last_error().expect("a stalled refresh must say so");
        assert!(reason.contains("did not finish within 60 s"), "{reason}");
    }

    #[tokio::test]
    async fn a_panicking_provider_does_not_retire_the_refresh_loop() {
        let clock = clock_at(16);
        let service = service_with_spot(&clock, Arc::new(PanickingSource));

        service.refresh_supervised().await;
        let reason = service.last_error().expect("a panic must say so");
        assert!(reason.contains("panicked"), "{reason}");
        // And the loop is still usable: a second iteration runs.
        service.refresh_supervised().await;
        assert!(service.last_error().unwrap().contains("panicked"));
    }

    #[test]
    fn a_spot_of_zero_says_why_the_forwards_are_missing() {
        let mut snapshot = crate::testing::sample_snapshot(clock_at(16).now());
        snapshot.spot_source = provider::SCHWAB.to_string();
        snapshot.spot.last = Decimal::ZERO;
        calibrate(&mut snapshot, &PricingParams::default());
        assert!(snapshot.forwards.is_empty());
        assert!(
            snapshot
                .degraded
                .iter()
                .any(|d| d.contains("schwab reported a spot of 0")),
            "{:?}",
            snapshot.degraded
        );
    }

    /// A service whose cadence is far longer than any test will wait, so the
    /// only thing that can produce a second refresh is the wake-up.
    fn slow_service(
        clock: &Arc<dyn Clock>,
        counting: &Arc<CountingSource>,
    ) -> (Arc<MarketService>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut registry = ProviderRegistry::new();
        registry.both(counting.clone());
        let chain = registry
            .chain(
                &[crate::testing::COUNTING.to_string()],
                &[crate::testing::COUNTING.to_string()],
            )
            .with_clock(clock.clone());
        let service = MarketService::new(
            Arc::new(chain),
            RefreshConfig {
                refresh_open: Duration::from_secs(300),
                refresh_closed: Duration::from_secs(300),
                ..RefreshConfig::default()
            },
        )
        .with_cache(Arc::new(
            CachedSnapshot::open(dir.path()).with_clock(clock.clone()),
        ))
        .with_clock(clock.clone());
        service.set_universe(vec![contract(7325, Right::Put)]);
        (Arc::new(service), dir)
    }

    /// Poll `f` on real time until it holds, or give up after `limit`.
    async fn within(limit: Duration, mut f: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + limit;
        while std::time::Instant::now() < deadline {
            if f() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        f()
    }

    /// Real time, not `start_paused`: the point is that the *notify* ends the
    /// sleep, and auto-advancing time would end it either way.
    #[tokio::test]
    async fn request_refresh_shortens_the_wait() {
        let clock = clock_at(16);
        let source = counting(&clock);
        let (service, _dir) = slow_service(&clock, &source);
        let _handle = service.spawn();

        assert!(
            within(Duration::from_secs(2), || service.current().is_some()).await,
            "the first refresh never landed"
        );
        let first = source.spot_calls();

        // The cadence is five minutes away; only the nudge can do this.
        service.request_refresh();
        assert!(
            within(Duration::from_secs(2), || source.spot_calls() > first).await,
            "request_refresh did not shorten the wait: still {first} fetches"
        );
    }

    /// A wall clock the test moves by hand, the way a suspend does: tokio's
    /// timer runs on `CLOCK_MONOTONIC`, which stops while the machine is
    /// asleep, so the sleep and the wall clock disagree on wake.
    #[derive(Debug)]
    struct JumpingClock(std::sync::Mutex<DateTime<Utc>>);

    impl JumpingClock {
        fn jump(&self, by: chrono::Duration) {
            let mut at = self.0.lock().unwrap();
            *at += by;
        }
    }

    impl Clock for JumpingClock {
        fn now(&self) -> DateTime<Utc> {
            *self.0.lock().unwrap()
        }
    }

    /// A service whose cadence is short enough that a test can watch two
    /// iterations go by.
    fn brisk_service(
        clock: &Arc<dyn Clock>,
        counting: &Arc<CountingSource>,
        cadence: Duration,
    ) -> (Arc<MarketService>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut registry = ProviderRegistry::new();
        registry.both(counting.clone());
        let chain = registry
            .chain(
                &[crate::testing::COUNTING.to_string()],
                &[crate::testing::COUNTING.to_string()],
            )
            .with_clock(clock.clone());
        let service = MarketService::new(
            Arc::new(chain),
            RefreshConfig {
                refresh_open: cadence,
                refresh_closed: cadence,
                ..RefreshConfig::default()
            },
        )
        .with_cache(Arc::new(
            CachedSnapshot::open(dir.path()).with_clock(clock.clone()),
        ))
        .with_clock(clock.clone());
        service.set_universe(vec![contract(7325, Right::Put)]);
        (Arc::new(service), dir)
    }

    /// R10, and the cost of getting it wrong.
    ///
    /// A resume must produce **one** refresh, not two. The loop refreshes at
    /// the top of each iteration, so the drift check has nothing to ask for;
    /// an extra `request_refresh()` there would store a `Notify` permit that
    /// ends the *next* sleep instantly, and every laptop lid would cost two
    /// chain fetches milliseconds apart. This asserts the second fetch after
    /// the jump waits out the cadence like any other.
    #[tokio::test]
    async fn a_wall_clock_jump_costs_exactly_one_extra_refresh() {
        let cadence = Duration::from_secs(1);
        let jumping = Arc::new(JumpingClock(std::sync::Mutex::new(
            Utc.with_ymd_and_hms(2026, 8, 31, 16, 0, 0).unwrap(),
        )));
        let clock: Arc<dyn Clock> = jumping.clone();
        let source = counting(&clock);
        let (service, _dir) = brisk_service(&clock, &source, cadence);
        let _handle = service.spawn();

        assert!(
            within(Duration::from_secs(2), || source.spot_calls() >= 1).await,
            "the first refresh never landed"
        );
        // Mid-sleep: the machine suspends for five minutes and comes back.
        jumping.jump(chrono::Duration::minutes(5));

        assert!(
            within(Duration::from_secs(3), || source.spot_calls() >= 2).await,
            "the loop never refreshed after the wake"
        );
        let after_wake = std::time::Instant::now();
        // The permit a redundant `request_refresh()` would have left behind
        // fires within microseconds; the honest next tick is a second away.
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(
            source.spot_calls(),
            2,
            "the wake produced a second, immediate refresh {}ms later",
            after_wake.elapsed().as_millis()
        );
    }

    /// R10 itself: a resume has to shorten a wait already in progress.
    ///
    /// `tokio::time::sleep` runs on `CLOCK_MONOTONIC`, which stops while the
    /// machine is suspended, so a drift check that only ran *after* the whole
    /// cadence had elapsed could never make the refresh earlier than doing
    /// nothing at all. Virtual time (`start_paused`) so the five-second
    /// slices cost the suite nothing: what is asserted is that the second
    /// fetch lands well inside the five-minute cadence.
    #[tokio::test(start_paused = true)]
    async fn a_wall_clock_jump_cuts_a_long_wait_short() {
        let cadence = Duration::from_secs(300);
        let jumping = Arc::new(JumpingClock(std::sync::Mutex::new(
            Utc.with_ymd_and_hms(2026, 8, 31, 16, 0, 0).unwrap(),
        )));
        let clock: Arc<dyn Clock> = jumping.clone();
        let source = counting(&clock);
        let (service, _dir) = brisk_service(&clock, &source, cadence);
        let _handle = service.spawn();

        assert!(
            virtually_within(Duration::from_secs(60), || source.spot_calls() >= 1).await,
            "the first refresh never landed"
        );
        // Mid-wait: the lid closes for half an hour.
        let asleep_at = tokio::time::Instant::now();
        jumping.jump(chrono::Duration::minutes(30));

        assert!(
            virtually_within(Duration::from_secs(60), || source.spot_calls() >= 2).await,
            "the resume never produced a refresh"
        );
        let waited = asleep_at.elapsed();
        assert!(
            waited < cadence,
            "the resume waited out the whole cadence ({waited:?}) instead of refreshing"
        );
    }

    /// [`within`], on tokio's clock — the only one that moves under
    /// `start_paused`.
    async fn virtually_within(limit: Duration, mut f: impl FnMut() -> bool) -> bool {
        let deadline = tokio::time::Instant::now() + limit;
        while tokio::time::Instant::now() < deadline {
            if f() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        f()
    }

    #[tokio::test]
    async fn a_paused_service_does_not_fetch_but_wakes_on_request() {
        let clock = clock_at(16);
        let source = counting(&clock);
        let (service, _dir) = slow_service(&clock, &source);
        service.set_paused(true);
        assert!(service.is_paused());
        let _handle = service.spawn();

        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            source.spot_calls(),
            0,
            "a paused service must not reach a provider"
        );
        assert!(service.current().is_none());

        // Un-pausing is itself a refresh request: the loop is asleep on a
        // five-minute cadence and has to be woken, not waited out.
        service.set_paused(false);
        assert!(
            within(Duration::from_secs(2), || source.spot_calls() > 0).await,
            "un-pausing did not resume fetching"
        );
    }

    #[test]
    fn the_pause_flag_is_config_the_shell_reads_not_policy_here() {
        // Old config files keep working, and nothing in this crate acts on it.
        assert!(!RefreshConfig::default().pause_when_hidden);
        let mut registry = ProviderRegistry::new();
        registry.both(Arc::new(FixtureSource::new(FixtureConfig::default())));
        let service = MarketService::new(
            Arc::new(registry.chain(&[], &[])),
            RefreshConfig {
                pause_when_hidden: true,
                ..RefreshConfig::default()
            },
        );
        assert!(!service.is_paused(), "the knob is not itself a pause");
    }

    #[tokio::test]
    async fn the_universe_is_deduplicated_and_sorted() {
        let clock = clock_at(16);
        let source = counting(&clock);
        let (service, _dir) = service_with(&clock, &source);
        service.set_universe(vec![
            contract(8200, Right::Call),
            contract(7325, Right::Put),
            contract(8200, Right::Call),
        ]);
        let universe = service.universe();
        assert_eq!(universe.len(), 2);
        assert!(universe.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(service.request().contracts.len(), 2);
    }

    #[tokio::test]
    async fn an_xsp_leg_is_quoted_by_its_own_symbol_and_as_its_spxw_proxy() {
        let clock = clock_at(16);
        let source = counting(&clock);
        let (service, _dir) = service_with(&clock, &source);
        let xsp = OptionContract::from_tos_code_any("XSP270219P732.5", 100).unwrap();
        let proxy = xsp.proxy_contract();
        assert_eq!(proxy.root, "SPXW");
        assert_eq!(proxy.strike, Decimal::from(7325));

        // The book holds the XSP leg; the model holds it and its own proxy.
        service.set_universe(vec![xsp.clone()]);
        service.set_extra_universe(vec![xsp.clone(), proxy.clone()]);
        let both = vec![proxy.clone(), xsp.clone()];
        assert_eq!(*service.universe(), both);
        assert_eq!(*service.extra_universe(), both);
        assert_eq!(service.request().contracts, both, "each once");

        // This fixture has no XSP: the proxy is quoted, and the leg's symbol
        // was still asked for.
        let snapshot = service.refresh_once().await.unwrap();
        assert!(snapshot.quotes.iter().any(|q| q.contract == proxy));
        assert!(!snapshot.quotes.iter().any(|q| q.contract == xsp));
        let asked = source.quoted_contracts();
        assert!(asked.contains(&xsp), "{asked:?}");
        assert!(asked.contains(&proxy), "{asked:?}");
        // One 25-point SPXW pair besides the leg and its proxy: everything
        // else on the wire is an XSP calibration candidate.
        assert_eq!(asked.iter().filter(|c| c.underlying == "SPX").count(), 3);
        assert!(asked
            .iter()
            .all(|c| c.underlying == "SPX" || c.underlying == "XSP"));
    }

    #[tokio::test]
    async fn the_extra_universe_is_quoted_alongside_the_book_and_survives_a_reload() {
        let clock = clock_at(16);
        let source = counting(&clock);
        let (service, _dir) = service_with(&clock, &source);
        // One extra the book already holds, one it does not.
        service.set_extra_universe(vec![
            contract(7500, Right::Put),
            contract(8200, Right::Call),
            contract(7500, Right::Put),
        ]);
        assert_eq!(service.extra_universe().len(), 2);
        let request = service.request();
        assert_eq!(request.contracts.len(), 3, "book ∪ extras, each once");
        assert!(request.contracts.windows(2).all(|w| w[0] < w[1]));

        let snapshot = service.refresh_once().await.unwrap();
        assert!(snapshot
            .quotes
            .iter()
            .any(|q| q.contract == contract(7500, Right::Put)));

        // A trades reload replaces the book and keeps the model...
        service.set_universe(vec![contract(7325, Right::Put)]);
        assert_eq!(service.extra_universe().len(), 2);
        assert_eq!(service.request().contracts.len(), 3);
        // ...and clearing the model keeps the book.
        service.set_extra_universe(Vec::new());
        assert_eq!(
            service.request().contracts,
            vec![contract(7325, Right::Put)]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_listing_is_cached_for_its_ttl_then_refetched() {
        let clock = clock_at(16);
        let source = counting(&clock);
        let (service, _dir) = service_with(&clock, &source);

        let first = service.expirations().await.unwrap();
        assert_eq!(first.source, crate::testing::COUNTING);
        assert!(!first.stale);
        assert!(first.degraded.is_empty(), "{:?}", first.degraded);
        assert_eq!(first.as_of, clock.now());
        assert!(first
            .find(
                chrono::NaiveDate::from_ymd_opt(2026, 10, 16).unwrap(),
                "SPX"
            )
            .is_some());
        assert!(first
            .find(
                chrono::NaiveDate::from_ymd_opt(2026, 10, 17).unwrap(),
                "SPX"
            )
            .is_none());

        tokio::time::advance(EXPIRATIONS_TTL.saturating_sub(Duration::from_secs(1))).await;
        assert_eq!(service.expirations().await.unwrap(), first);
        assert_eq!(source.expiration_calls(), 1, "served from memory");

        tokio::time::advance(Duration::from_secs(2)).await;
        service.expirations().await.unwrap();
        assert_eq!(source.expiration_calls(), 2, "re-fetched past the TTL");
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_refetch_serves_the_previous_answer_marked_stale() {
        let clock = clock_at(16);
        let source = counting(&clock);
        let (service, _dir) = service_with(&clock, &source);
        let listing = service.expirations().await.unwrap();
        let oct = listing
            .find(
                chrono::NaiveDate::from_ymd_opt(2026, 10, 16).unwrap(),
                "SPX",
            )
            .unwrap()
            .clone();
        let quotes = service.chain(&oct, ChainScope::Near).await.unwrap();
        assert!(!quotes.stale);

        source.set_chain_failing(true);
        tokio::time::advance(EXPIRATIONS_TTL + Duration::from_secs(1)).await;

        let stale = service.expirations().await.unwrap();
        assert!(stale.stale);
        assert_eq!(stale.expirations, listing.expirations);
        assert_eq!(
            stale.as_of, listing.as_of,
            "the age is the original fetch's"
        );
        assert!(
            stale.degraded.iter().any(|d| d.contains("did not answer")),
            "{:?}",
            stale.degraded
        );
        let stale_chain = service.chain(&oct, ChainScope::Near).await.unwrap();
        assert!(stale_chain.stale);
        assert_eq!(stale_chain.quotes, quotes.quotes);
        assert!(stale_chain
            .degraded
            .iter()
            .any(|d| d.contains("did not answer")));
        // Still failing: the next call tries again rather than trusting the
        // stale answer as fresh.
        let calls = source.chain_calls();
        service.chain(&oct, ChainScope::Near).await.unwrap();
        assert_eq!(source.chain_calls(), calls + 1);

        // Recovery replaces the stale answer.
        source.set_chain_failing(false);
        assert!(!service.expirations().await.unwrap().stale);
        assert!(!service.chain(&oct, ChainScope::Near).await.unwrap().stale);
    }

    #[tokio::test]
    async fn with_nothing_cached_a_failure_is_an_error_naming_every_rung() {
        let clock = clock_at(16);
        let mut registry = ProviderRegistry::new();
        registry.both(Arc::new(FailingSource::new(provider::SCHWAB, "no token")));
        registry.options(Arc::new(crate::testing::PartialQuotes::new(1)));
        let chain = registry
            .chain(
                &[provider::SCHWAB.to_string()],
                &[
                    provider::SCHWAB.to_string(),
                    crate::testing::PARTIAL.to_string(),
                ],
            )
            .with_clock(clock.clone());
        let service =
            MarketService::new(Arc::new(chain), RefreshConfig::default()).with_clock(clock);
        let err = service.expirations().await.unwrap_err();
        match &err {
            crate::MarketDataError::AllSourcesFailed {
                capability,
                reasons,
            } => {
                assert_eq!(*capability, "option chain");
                assert_eq!(
                    reasons,
                    &vec![
                        "schwab is not configured: no token".to_string(),
                        "partial: cannot list option chains".to_string(),
                    ]
                );
            }
            other => panic!("{other}"),
        }
        let oct = ChainExpiry {
            expiry: chrono::NaiveDate::from_ymd_opt(2026, 10, 16).unwrap(),
            root: "SPX".into(),
            settlement: wingspan_core::contract::Settlement::Am,
            kind: crate::source::ExpiryKind::Monthly,
        };
        let err = service.chain(&oct, ChainScope::Near).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("partial: cannot quote an option chain"),
            "{err}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_chain_is_cached_for_one_cadence_and_windowed_around_spot() {
        let clock = clock_at(16);
        let source = counting(&clock);
        let (service, dir) = service_with(&clock, &source);
        let listing = service.expirations().await.unwrap();
        let oct = listing
            .find(
                chrono::NaiveDate::from_ymd_opt(2026, 10, 16).unwrap(),
                "SPX",
            )
            .unwrap()
            .clone();

        // Before the first snapshot there is no spot to centre a window on.
        let quotes = service.chain(&oct, ChainScope::Near).await.unwrap();
        assert_eq!(source.last_window(), None);
        assert!(quotes.quotes.iter().all(|q| oct.contains(&q.contract)));
        assert!(quotes
            .quotes
            .windows(2)
            .all(|w| w[0].contract < w[1].contract));
        assert_eq!(quotes.expiry, oct);
        // The chain is not the book's market: nothing published, nothing
        // written to disk.
        assert!(service.current().is_none());
        assert!(CachedSnapshot::open(dir.path()).snapshot().is_none());

        service.refresh_once().await.unwrap();
        assert_eq!(service.refresh_interval(), Duration::from_secs(15));
        tokio::time::advance(Duration::from_secs(14)).await;
        service.chain(&oct, ChainScope::Near).await.unwrap();
        assert_eq!(source.chain_calls(), 1, "inside one cadence: cached");

        tokio::time::advance(Duration::from_secs(2)).await;
        service.chain(&oct, ChainScope::Near).await.unwrap();
        assert_eq!(source.chain_calls(), 2);
        let (lo, hi) = source.last_window().unwrap();
        assert_eq!((lo, hi), (Decimal::from(5425), Decimal::from(9300)));
    }

    /// A held tail hedge or a modeled far strike outside 0.70–1.20 × spot
    /// still gets a chain row from a per-symbol provider: the window stretches
    /// to take in every book and model strike *of that expiry* — and only of
    /// that expiry.
    #[tokio::test]
    async fn the_window_stretches_to_every_strike_held_or_modeled_in_that_expiry() {
        let clock = clock_at(16);
        let source = counting(&clock);
        let (service, _dir) = service_with(&clock, &source);
        let feb = ChainExpiry {
            expiry: chrono::NaiveDate::from_ymd_opt(2027, 2, 19).unwrap(),
            root: "SPX".into(),
            settlement: wingspan_core::contract::Settlement::Am,
            kind: crate::source::ExpiryKind::Monthly,
        };
        let october = |strike: i64| OptionContract {
            expiry: chrono::NaiveDate::from_ymd_opt(2026, 10, 16).unwrap(),
            ..contract(strike, Right::Put)
        };
        // `contract` is on the February monthly: a held 5000 put below the
        // window, a modeled 9500 call above it — and an October strike far
        // outside both, which must not stretch February's window.
        service.set_universe(vec![contract(5000, Right::Put), october(100)]);
        service.set_extra_universe(vec![contract(9500, Right::Call), october(12_000)]);
        service.refresh_once().await.unwrap();

        service.chain(&feb, ChainScope::Near).await.unwrap();
        assert_eq!(
            source.last_window(),
            Some((Decimal::from(5000), Decimal::from(9500)))
        );

        // An expiry nothing is held in keeps the plain window around spot.
        let nov = ChainExpiry {
            expiry: chrono::NaiveDate::from_ymd_opt(2026, 11, 20).unwrap(),
            ..feb.clone()
        };
        service.chain(&nov, ChainScope::Near).await.unwrap();
        assert_eq!(
            source.last_window(),
            Some((Decimal::from(5425), Decimal::from(9300)))
        );
    }

    /// `All` is the Model tab's "All" strikes button: no window at all, so a
    /// per-symbol provider quotes every strike it lists — the 3000 put on a
    /// six-month expiry that `Near` would never have asked for.
    #[tokio::test(start_paused = true)]
    async fn an_all_scope_chain_asks_for_every_strike_and_answers_near_requests_too() {
        let clock = clock_at(16);
        let source = counting(&clock);
        let (service, _dir) = service_with(&clock, &source);
        service.refresh_once().await.unwrap();
        let listing = service.expirations().await.unwrap();
        let oct = listing
            .find(
                chrono::NaiveDate::from_ymd_opt(2026, 10, 16).unwrap(),
                "SPX",
            )
            .unwrap()
            .clone();

        // A windowed chain in the cache is not an answer to "All"...
        service.chain(&oct, ChainScope::Near).await.unwrap();
        assert_eq!(source.chain_calls(), 1);
        assert!(source.last_window().is_some());
        let whole = service.chain(&oct, ChainScope::All).await.unwrap();
        assert_eq!(
            source.chain_calls(),
            2,
            "a windowed chain cannot stand in for the whole one"
        );
        assert_eq!(source.last_window(), None, "All passes no window");
        assert_eq!(whole.scope, ChainScope::All);

        // ...but the whole chain answers both scopes for the rest of the cadence.
        tokio::time::advance(Duration::from_secs(14)).await;
        assert_eq!(
            service.chain(&oct, ChainScope::Near).await.unwrap(),
            whole,
            "a whole chain holds everything the window would"
        );
        service.chain(&oct, ChainScope::All).await.unwrap();
        assert_eq!(source.chain_calls(), 2);

        // Once it ages out, a Near request goes back to the window: the
        // tails are only paid for while All is on screen.
        tokio::time::advance(Duration::from_secs(2)).await;
        let near = service.chain(&oct, ChainScope::Near).await.unwrap();
        assert_eq!(source.chain_calls(), 3);
        assert!(source.last_window().is_some());
        assert_eq!(near.scope, ChainScope::Near);
    }

    /// When the fetch fails, the stale fallback is whatever chain is cached
    /// for the expiry — a windowed one answers an `All` request too, marked
    /// stale with the sentence that says why.
    #[tokio::test(start_paused = true)]
    async fn a_failed_all_fetch_falls_back_to_the_stale_windowed_chain() {
        let clock = clock_at(16);
        let source = counting(&clock);
        let (service, _dir) = service_with(&clock, &source);
        service.refresh_once().await.unwrap();
        let listing = service.expirations().await.unwrap();
        let oct = listing
            .find(
                chrono::NaiveDate::from_ymd_opt(2026, 10, 16).unwrap(),
                "SPX",
            )
            .unwrap()
            .clone();
        let near = service.chain(&oct, ChainScope::Near).await.unwrap();

        source.set_chain_failing(true);
        let stale = service.chain(&oct, ChainScope::All).await.unwrap();
        assert!(stale.stale);
        assert_eq!(stale.scope, ChainScope::Near);
        assert_eq!(stale.quotes, near.quotes);
        assert!(stale.degraded.iter().any(|d| d.contains("did not answer")));
    }

    #[tokio::test]
    async fn at_most_eight_chains_are_kept_and_the_oldest_goes_first() {
        let clock = clock_at(16);
        let source = counting(&clock);
        let (service, _dir) = service_with(&clock, &source);
        let listing = service.expirations().await.unwrap();
        let picked: Vec<ChainExpiry> = listing
            .expirations
            .iter()
            .take(MAX_CACHED_CHAINS + 1)
            .cloned()
            .collect();
        for expiry in &picked {
            service.chain(expiry, ChainScope::Near).await.unwrap();
        }
        assert_eq!(source.chain_calls(), MAX_CACHED_CHAINS + 1);
        assert_eq!(lock(&service.chain_cache).len(), MAX_CACHED_CHAINS);

        // The newest is still cached...
        service
            .chain(picked.last().unwrap(), ChainScope::Near)
            .await
            .unwrap();
        assert_eq!(source.chain_calls(), MAX_CACHED_CHAINS + 1);
        // ...the first one fetched was evicted.
        service.chain(&picked[0], ChainScope::Near).await.unwrap();
        assert_eq!(source.chain_calls(), MAX_CACHED_CHAINS + 2);
    }

    // ---- History mode -------------------------------------------------

    use crate::history::HistorySource;
    use std::sync::atomic::AtomicUsize;

    fn ny(y: i32, m: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        chrono_tz::America::New_York
            .with_ymd_and_hms(y, m, d, h, mi, 0)
            .unwrap()
            .with_timezone(&Utc)
    }

    /// Monday 2026-08-24, 11:15 New York — a week before the test present.
    fn travelled_to() -> DateTime<Utc> {
        ny(2026, 8, 24, 11, 15)
    }

    /// The fixture's synthetic history, counting what it is asked.
    #[derive(Debug)]
    struct CountingHistory {
        inner: FixtureSource,
        spot_calls: AtomicUsize,
        expiration_calls: AtomicUsize,
    }

    impl CountingHistory {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                inner: FixtureSource::new(FixtureConfig::default())
                    .with_history_anchor(ny(2026, 8, 31, 12, 0)),
                spot_calls: AtomicUsize::new(0),
                expiration_calls: AtomicUsize::new(0),
            })
        }

        fn spot_calls(&self) -> usize {
            self.spot_calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl HistorySource for CountingHistory {
        fn name(&self) -> &'static str {
            provider::FIXTURE
        }

        fn health(&self) -> wingspan_core::market::Health {
            HistorySource::health(&self.inner)
        }

        fn earliest(&self) -> Option<DateTime<Utc>> {
            HistorySource::earliest(&self.inner)
        }

        async fn spot_at(
            &self,
            underlying: &str,
            at: DateTime<Utc>,
        ) -> Result<wingspan_core::market::UnderlyingQuote> {
            self.spot_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.spot_at(underlying, at).await
        }

        async fn quotes_at(
            &self,
            contracts: &[OptionContract],
            at: DateTime<Utc>,
        ) -> Result<Vec<OptionQuote>> {
            self.inner.quotes_at(contracts, at).await
        }

        async fn expirations_at(
            &self,
            underlying: &str,
            at: DateTime<Utc>,
        ) -> Result<Vec<ChainExpiry>> {
            self.expiration_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.expirations_at(underlying, at).await
        }

        async fn chain_at(
            &self,
            underlying: &str,
            expiry: &ChainExpiry,
            window: Option<(Decimal, Decimal)>,
            at: DateTime<Utc>,
        ) -> Result<Vec<OptionQuote>> {
            self.inner.chain_at(underlying, expiry, window, at).await
        }
    }

    /// The history chain at `at` over `history`.
    fn history_chain(history: &Arc<CountingHistory>, at: DateTime<Utc>) -> Arc<FallbackChain> {
        let mut registry = ProviderRegistry::new();
        registry.history(history.clone());
        Arc::new(registry.history_chain_at(at).unwrap())
    }

    /// `service` switched to `at` the way the app does it: preview, then
    /// enter.
    async fn travel(
        service: &MarketService,
        history: &Arc<CountingHistory>,
        at: DateTime<Utc>,
    ) -> MarketSnapshot {
        let chain = history_chain(history, at);
        let book = (*service.universe()).clone();
        let snapshot = service.preview(&chain, book.clone()).await.unwrap();
        service.enter_history(chain, snapshot.clone(), book);
        snapshot
    }

    fn disk_bytes(dir: &tempfile::TempDir) -> Option<Vec<u8>> {
        std::fs::read(dir.path().join(crate::cache::SNAPSHOT_FILE)).ok()
    }

    #[tokio::test]
    async fn a_preview_resolves_the_book_and_the_extras_at_t_and_publishes_nothing() {
        let clock = clock_at(16);
        let source = counting(&clock);
        let (service, dir) = service_with(&clock, &source);
        let rx = service.subscribe();
        let xsp = OptionContract::from_tos_code_any("XSP270219P732.5", 100).unwrap();
        service.set_extra_universe(vec![contract(7500, Right::Put)]);
        let history = CountingHistory::new();
        let at = travelled_to();

        let snapshot = service
            .preview(
                &history_chain(&history, at),
                vec![xsp.clone(), contract(8200, Right::Call)],
            )
            .await
            .unwrap();
        assert_eq!(snapshot.as_of, at);
        assert_eq!(snapshot.spot_source, provider::FIXTURE);
        // With proxies like `set_universe`, plus the model's extras.
        for wanted in [
            xsp.proxy_contract(),
            contract(8200, Right::Call),
            contract(7500, Right::Put),
        ] {
            assert!(
                snapshot.quotes.iter().any(|q| q.contract == wanted),
                "{wanted:?}"
            );
        }
        // This history holds SPX alone, so the XSP leg falls back and says so.
        assert!(!snapshot.quotes.iter().any(|q| q.contract.root == "XSP"));
        assert!(snapshot
            .degraded
            .contains(&"XSP priced from SPX (no XSP quotes from fixture)".to_string()));
        // Forwards calibrated like a refresh.
        assert!(!snapshot.forwards.is_empty());

        // And nothing happened to the service.
        assert!(service.current().is_none());
        assert!(!rx.has_changed().unwrap());
        assert!(disk_bytes(&dir).is_none());
        assert!(!service.in_history());
        assert_eq!(service.epoch(), 0);
        assert_eq!(source.spot_calls(), 0, "the live ladder was not asked");
    }

    /// The race a reviewer found: a refresh that begins right after the
    /// switch (the timer, or a stored nudge) carries the new epoch and the
    /// history chain, so it is not discarded. It must quote the **as-of**
    /// book — which only works if the switch installed that universe itself,
    /// under its lock, rather than leaving it to a later `set_universe`.
    #[tokio::test]
    async fn the_switch_installs_the_as_of_universe_with_the_chain() {
        let clock = clock_at(16);
        let source = counting(&clock);
        let (service, _dir) = service_with(&clock, &source);
        let history = CountingHistory::new();
        let at = travelled_to();
        let chain = history_chain(&history, at);
        // Held at `at` only: not in the live universe the service has.
        let as_of_only = contract(7350, Right::Put);
        assert!(!service.universe().contains(&as_of_only));
        let book = vec![as_of_only.clone(), contract(8200, Right::Call)];
        let snapshot = service.preview(&chain, book.clone()).await.unwrap();
        service.enter_history(chain, snapshot, book);

        // No `set_universe` in between: the window the race lives in.
        assert!(service.universe().contains(&as_of_only));
        let refreshed = service.refresh_once().await.unwrap();
        assert_eq!(refreshed.as_of, at);
        assert!(
            refreshed.quotes.iter().any(|q| q.contract == as_of_only),
            "the first fetch at T quotes the as-of book"
        );
    }

    #[tokio::test]
    async fn entering_history_publishes_t_and_every_fetch_then_answers_for_t() {
        let clock = clock_at(16);
        let source = counting(&clock);
        let (service, dir) = service_with(&clock, &source);
        let live = service.refresh_once().await.unwrap();
        let on_disk = disk_bytes(&dir).expect("the live snapshot was persisted");
        service.expirations().await.unwrap();
        assert_eq!(source.expiration_calls(), 1);
        service
            .last_error
            .store(Some(Arc::new("an old failure".into())));
        let mut rx = service.subscribe();
        rx.borrow_and_update();

        let history = CountingHistory::new();
        let at = travelled_to();
        let snapshot = travel(&service, &history, at).await;

        assert!(service.in_history());
        assert!(service.ladder().is_historical());
        assert!(service.history_chain().is_some());
        assert_eq!(service.epoch(), 1);
        assert_eq!(*service.current().unwrap(), snapshot);
        assert!(rx.has_changed().unwrap());
        assert_eq!(*rx.borrow_and_update().clone().unwrap(), snapshot);
        assert!(service.last_error().is_none());
        assert_ne!(snapshot.spot.last, live.spot.last);
        assert_eq!(
            service.market_date(),
            chrono::NaiveDate::from_ymd_opt(2026, 8, 24).unwrap()
        );
        // Provider health keeps describing the live providers.
        let health = service.provider_health();
        assert_eq!(health.len(), 1);
        assert_eq!(health[0].name, crate::testing::COUNTING);

        // The listing comes from the past, not from the live cache it had.
        let listing = service.expirations().await.unwrap();
        assert_eq!(listing.source, provider::FIXTURE);
        assert_eq!(listing.as_of, at);
        assert_eq!(
            listing.expirations[0].expiry,
            chrono::NaiveDate::from_ymd_opt(2026, 8, 24).unwrap()
        );
        assert_eq!(
            source.expiration_calls(),
            1,
            "the live ladder was not asked"
        );
        let oct = listing
            .find(
                chrono::NaiveDate::from_ymd_opt(2026, 10, 16).unwrap(),
                "SPX",
            )
            .unwrap()
            .clone();
        let chain = service.chain(&oct, ChainScope::Near).await.unwrap();
        assert_eq!(chain.as_of, at);
        assert!(chain.quotes.iter().all(|q| q.as_of == at));
        assert_eq!(source.chain_calls(), 0);

        // An explicit refresh fetches through the past and never touches disk.
        let spot_calls = source.spot_calls();
        let refreshed = service.refresh_once().await.unwrap();
        assert_eq!(refreshed.as_of, at);
        assert_eq!(refreshed.spot, snapshot.spot);
        assert_eq!(source.spot_calls(), spot_calls);
        assert_eq!(history.spot_calls(), 2, "the preview and this refresh");
        assert_eq!(
            disk_bytes(&dir).unwrap(),
            on_disk,
            "the past is never persisted"
        );
    }

    #[tokio::test]
    async fn leaving_history_republishes_the_live_snapshot_and_goes_back_to_the_live_ladder() {
        let clock = clock_at(16);
        let source = counting(&clock);
        let (service, dir) = service_with(&clock, &source);
        let live = service.refresh_once().await.unwrap();
        let history = CountingHistory::new();
        travel(&service, &history, travelled_to()).await;
        // Moving from one past instant to another keeps the live stash.
        travel(&service, &history, ny(2026, 8, 20, 15, 0)).await;
        assert_eq!(service.epoch(), 2);
        let listing = service.expirations().await.unwrap();
        assert_eq!(listing.source, provider::FIXTURE);
        let mut rx = service.subscribe();
        rx.borrow_and_update();

        service.leave_history();
        assert!(!service.in_history());
        assert!(!service.ladder().is_historical());
        assert_eq!(service.epoch(), 3);
        assert!(
            Arc::ptr_eq(&service.current().unwrap(), &live),
            "the live stash"
        );
        assert!(Arc::ptr_eq(&rx.borrow_and_update().clone().unwrap(), &live));
        assert!(
            lock(&service.expirations_cache).is_empty(),
            "the past listing is gone"
        );
        assert_eq!(
            service.market_date(),
            chrono::NaiveDate::from_ymd_opt(2026, 8, 31).unwrap()
        );

        // Leaving again is a no-op.
        service.leave_history();
        assert_eq!(service.epoch(), 3);

        // The next refresh is live again, and persisted again.
        let spot_calls = source.spot_calls();
        let refreshed = service.refresh_once().await.unwrap();
        assert_eq!(refreshed.as_of, clock.now());
        assert_eq!(source.spot_calls(), spot_calls + 1);
        let cached = CachedSnapshot::open(dir.path()).snapshot().unwrap();
        assert_eq!(cached.as_of, clock.now());
    }

    #[tokio::test]
    async fn leaving_history_with_no_live_snapshot_leaves_the_screen_empty_not_historical() {
        let clock = clock_at(16);
        let source = counting(&clock);
        let (service, _dir) = service_with(&clock, &source);
        assert!(service.current().is_none());
        travel(&service, &CountingHistory::new(), travelled_to()).await;
        assert!(service.current().is_some());
        service.leave_history();
        assert!(service.current().is_none());
    }

    /// The straddle rule: a live fetch on the wire when the user travels must
    /// not overwrite the past with the present, nor write the cache.
    #[tokio::test]
    async fn a_live_refresh_that_straddles_a_switch_publishes_and_persists_nothing() {
        let clock = clock_at(16);
        let dir = tempfile::tempdir().unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let mut registry = ProviderRegistry::new();
        registry.both(Arc::new(GatedSource {
            inner: FixtureSource::new(FixtureConfig::default()).with_clock(clock.clone()),
            entered: entered.clone(),
            release: release.clone(),
        }));
        let chain = registry
            .chain(
                &[crate::testing::COUNTING.to_string()],
                &[crate::testing::COUNTING.to_string()],
            )
            .with_clock(clock.clone());
        let service = Arc::new(
            MarketService::new(Arc::new(chain), RefreshConfig::default())
                .with_cache(Arc::new(
                    CachedSnapshot::open(dir.path()).with_clock(clock.clone()),
                ))
                .with_clock(clock.clone()),
        );
        service.set_universe(vec![contract(7325, Right::Put)]);

        let refreshing = tokio::spawn({
            let service = service.clone();
            async move { service.refresh_once().await }
        });
        entered.notified().await;
        let snapshot = travel(&service, &CountingHistory::new(), travelled_to()).await;
        release.notify_one();
        let returned = refreshing.await.unwrap().unwrap();

        assert_eq!(*returned, snapshot, "the caller gets what is current");
        assert_eq!(
            *service.current().unwrap(),
            snapshot,
            "the past stays on screen"
        );
        assert!(service.last_error().is_none());
        assert!(
            disk_bytes(&dir).is_none(),
            "the straddling fetch was not persisted"
        );

        // Same for a live listing on the wire when the user travels: the
        // caller is answered, but nothing is cached into history mode.
        service.leave_history();
        let listing = tokio::spawn({
            let service = service.clone();
            async move { service.expirations().await }
        });
        entered.notified().await;
        travel(&service, &CountingHistory::new(), travelled_to()).await;
        release.notify_one();
        let answered = listing.await.unwrap().unwrap();
        assert_eq!(answered.source, crate::testing::COUNTING);
        assert!(
            lock(&service.expirations_cache).is_empty(),
            "a live listing must not be cached into history mode"
        );
    }

    /// In history mode the loop does not fetch on its timer — the market at
    /// `T` cannot change — but a request still fetches, through the past.
    #[tokio::test]
    async fn in_history_the_loop_fetches_only_when_asked() {
        let clock = clock_at(16);
        let source = counting(&clock);
        let (service, dir) = brisk_service(&clock, &source, Duration::from_millis(300));
        let _handle = service.spawn();
        assert!(
            within(Duration::from_secs(2), || source.spot_calls() >= 1).await,
            "the first refresh never landed"
        );
        let history = CountingHistory::new();
        travel(&service, &history, travelled_to()).await;
        assert_eq!(history.spot_calls(), 1, "the preview");
        let live_calls = source.spot_calls();
        let on_disk = disk_bytes(&dir);

        // Several cadences go by: nothing is fetched from either ladder.
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(
            source.spot_calls() <= live_calls + 1,
            "at most one live fetch already on the wire at the switch"
        );
        let live_calls = source.spot_calls();
        tokio::time::sleep(Duration::from_millis(1000)).await;
        assert_eq!(source.spot_calls(), live_calls, "the live ladder idles");
        assert_eq!(history.spot_calls(), 1, "the timer does not fetch the past");

        // A request does.
        service.request_refresh();
        assert!(
            within(Duration::from_secs(2), || history.spot_calls() == 2).await,
            "a request in history mode must fetch through the past"
        );
        assert_eq!(service.current().unwrap().as_of, travelled_to());
        assert_eq!(disk_bytes(&dir), on_disk);

        // Leaving wakes the loop for a live fetch at once.
        service.leave_history();
        assert!(
            within(Duration::from_secs(2), || source.spot_calls() > live_calls).await,
            "leaving history did not wake the loop"
        );
        assert!(
            within(Duration::from_secs(2), || service.current().unwrap().as_of
                == clock.now())
            .await
        );
    }

    /// Under time travel `now()` is pinned, so a resume from suspend must be
    /// noticed on the wall clock.
    #[tokio::test(start_paused = true)]
    async fn the_suspend_check_reads_the_wall_clock_not_the_travelled_one() {
        let jumping = Arc::new(JumpingClock(std::sync::Mutex::new(
            Utc.with_ymd_and_hms(2026, 8, 31, 16, 0, 0).unwrap(),
        )));
        let travel_clock = Arc::new(crate::clock::TravelClock::new(jumping.clone()));
        travel_clock.pin(Some(travelled_to()));
        let clock: Arc<dyn Clock> = travel_clock;
        let source = counting(&clock);
        let (service, _dir) = brisk_service(&clock, &source, Duration::from_secs(300));

        let waiting = tokio::spawn({
            let service = service.clone();
            async move { service.wait_for_next_refresh().await }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        jumping.jump(chrono::Duration::minutes(30));
        let woke = tokio::time::timeout(Duration::from_secs(30), waiting)
            .await
            .expect("the jump was not noticed")
            .unwrap();
        assert_eq!(woke, Wake::ClockJump);
    }

    #[test]
    fn the_oldest_retained_symbol_goes_first() {
        let service = MarketService::new(
            Arc::new(ProviderRegistry::new().chain(&[], &[])),
            RefreshConfig::default(),
        );
        let symbol = |i: usize| format!("S{}", char::from(b'A' + u8::try_from(i).unwrap()));
        for i in 0..MAX_RETAINED + 2 {
            let mut snapshot = crate::testing::sample_snapshot(clock_at(16).now());
            snapshot.spot.symbol = symbol(i);
            service.switch_underlying(UnderlyingSwitch {
                underlying: symbol(i),
                book: Vec::new(),
                snapshot,
                history: None,
            });
        }
        assert_eq!(lock(&service.retained).len(), MAX_RETAINED);
        assert!(service.retained(&symbol(0)).is_none());
        assert!(service.retained(&symbol(1)).is_some());
    }

    #[test]
    fn a_cached_listing_drops_what_expired_since() {
        let day = |d| chrono::NaiveDate::from_ymd_opt(2026, 9, d).unwrap();
        let listing = ChainListing {
            as_of: clock_at(16).now(),
            source: provider::FIXTURE.to_string(),
            stale: false,
            degraded: Vec::new(),
            expirations: [1, 2]
                .into_iter()
                .map(|d| ChainExpiry {
                    expiry: day(d),
                    root: "SPXW".into(),
                    settlement: wingspan_core::contract::Settlement::Pm,
                    kind: crate::source::ExpiryKind::Daily,
                })
                .collect(),
        };
        let pruned = without_expired(listing, day(2));
        assert_eq!(pruned.expirations.len(), 1);
        assert_eq!(pruned.expirations[0].expiry, day(2));
    }
}
