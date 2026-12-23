//! Application state: the book, the market, and the one place they meet.
//!
//! # Why the marks come from the models
//!
//! `docs/IPC.md` freezes an invariant — *the `t0` risk-graph line evaluated at
//! spot equals the dashboard's `pnl_total`*. The only way to guarantee that is
//! to price both from the same function, so the [`MarkSource`] handed to
//! `wingspan-core`'s P&L is [`ModelMarks`]: the pricing crate's own
//! `value_now`, which reproduces the provider's mark exactly whenever the IV
//! solve succeeded and is an honest model value when it did not.
//!
//! Everything expensive is computed once per snapshot and cached by pointer
//! identity, so a handler polling `/trades` does not re-solve the vol surface.
//!
//! # Where the book comes from
//!
//! The book behind [`Published`] is decided by [`resolve_source`], the one
//! function that ever weighs the trade source the trader chose against
//! `[trades]`'s deployer defaults — mirroring the old folder era's
//! `start_root`/`resolve_active`, now over [`crate::source::SourceRequest`]
//! instead of a bare path. [`read_source`] is the one function that turns a
//! resolved source into a book: cache-first at boot, live otherwise, with a
//! cached copy as the fallback when a live fetch fails. Every public mutator
//! — [`AppState::reload`], [`AppState::set_source`], [`AppState::clear_source`],
//! [`AppState::refetch`] — is built out of those two functions plus
//! [`AppState::publish`], so there is exactly one place each of "what wins?",
//! "how do we read it?" and "how does the rest of the app find out?" is
//! decided.
//!
//! # Time travel
//!
//! [`AppState::set_time`] makes a past instant "now" for the whole app, in
//! place — like the daily valuation-date roll and like a source change, never
//! by rebuilding the runtime. Everything that values reads one
//! [`TravelClock`]; pinning it is what moves "now". The switch is
//! **fetch-then-commit**: the historical snapshot (and any settlement closes
//! the book needs) are fetched first with nothing published, and only when
//! that worked are the clock pinned, the market service put in history mode
//! and the book — re-assembled from the text of the last load, never from the
//! network — published as of the instant, all without an `.await` in between.
//! A refused move therefore changes nothing anyone can observe. See
//! `docs/ARCHITECTURE.md` ("Time travel") for what is gated while travelling.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use arc_swap::{ArcSwap, ArcSwapOption};
use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::Decimal;
use tokio::sync::broadcast;
use wingspan_core::book::{self, AssembledTrade, Book, LoadOptions};
use wingspan_core::contract::{
    group_of, index_proxy, is_index, normalize_symbol, settlement_for_root, weekly_root,
    Instrument, OptionContract, Right, Settlement, DEFAULT_UNDERLYING,
};
use wingspan_core::dates::is_monthly_expiry;
use wingspan_core::legs::LegSourceInfo;
use wingspan_core::market::{MarketSnapshot, OptionQuote};
use wingspan_core::position::{MarkSource, Settled};
use wingspan_core::sheet::RowOrigin;
use wingspan_core::statement::Statement;
use wingspan_core::warning::Warning;
use wingspan_marketdata::clock::system_clock;
use wingspan_marketdata::{provider, GreeksMode};
use wingspan_marketdata::{
    ChainExpiry, ChainListing, ChainQuotes, ChainScope, Clock, ExpiryKind, HistorySource,
    MarketDataError, MarketService, ProviderRegistry, RefreshConfig, Schwab, Tastytrade, ThetaData,
    TravelClock, UnderlyingSwitch,
};
use wingspan_pricing::position::{Position, PositionLeg, UnitLeg};
use wingspan_pricing::{
    ContractAnalytics, ForwardCurve, Greeks, Market, PricingParams, PricingWarning, ProviderGreeks,
    Valuation,
};

use crate::active_underlying;
use crate::closes::{ClosePrint, Closes};
use crate::config::Config;
use crate::error::ApiError;
use crate::providers::{self, Providers, ReloadableStatementIv};
use crate::saved_source::{self, SavedSource};
use crate::source::{
    self, cache, ActiveSource, ProbeReport, SourceError, SourceKind, SourceRef, SourceRequest,
    TradeSource,
};

/// How the app was started — the knobs tests and `--demo` reach for.
#[derive(Clone)]
pub struct AppOptions {
    /// `serve --demo`: fixtures + the synthetic provider, no network.
    pub demo: bool,
    /// `serve --dev`: Vite serves the SPA on :5173 and proxies `/api` here,
    /// so this process must not also answer with a stale embedded bundle.
    pub dev: bool,
    /// Pin "today" so DIT/DTE (and therefore tests) do not rot.
    pub valuation_date: Option<NaiveDate>,
    pub clock: Arc<dyn Clock>,
    /// Overrides `[trades]`'s configured default: the `--demo` fixtures, or a
    /// CLI argument. A fully resolved reference rather than a raw path, so
    /// this can name a sheet or a CSV file exactly as easily as the other.
    pub source_override: Option<SourceRef>,
    /// Whether the source the user chose is read at all — see
    /// [`SavedSourcePolicy`].
    pub saved_source: SavedSourcePolicy,
    /// Credential values the caller parsed for itself, from every
    /// `[…] env_file`, keyed by variable name.
    ///
    /// The desktop reads those files with `env_file::parse` and passes the
    /// values here rather than exporting them, so a secret never enters the
    /// process environment. Empty everywhere else — the CLI exports the files
    /// — and the real environment wins over it either way.
    pub secrets: std::collections::BTreeMap<String, String>,
    /// What the demo's synthetic market lists. Ignored without `demo`.
    pub demo_prices: providers::DemoPrices,
    /// Start on the underlying the last run was on, and remember a switch
    /// for the next one (`<state_dir>/underlying.json`). `false` — the CLI,
    /// which prints one answer and must not move the app's symbol — starts on
    /// SPX and never touches the file, as do `demo` and
    /// [`SavedSourcePolicy::Ignore`] whatever this says.
    pub remember_underlying: bool,
}

/// Does this run honour `<state_dir>/trade_source.json`?
///
/// Load-bearing, not a convenience. [`AppState::build`] reads the saved
/// record *before* it looks at `source_override`, so "Load demo book" on an
/// install that has a source chosen would otherwise price the user's **real**
/// book off the synthetic fixture provider, valued on a fixture day, and
/// report it as `source: "sheet"`. Under [`SavedSourcePolicy::Ignore`] the
/// record is skipped without being read, written or removed: the demo shows
/// the demo, and leaving it puts the chosen source straight back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SavedSourcePolicy {
    /// The saved source wins, as it does on every ordinary boot.
    #[default]
    Honour,
    /// Pretend there is no record. Nothing on disk is touched.
    Ignore,
}

impl std::fmt::Debug for AppOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppOptions")
            .field("demo", &self.demo)
            .field("dev", &self.dev)
            .field("valuation_date", &self.valuation_date)
            .field("source_override", &self.source_override)
            .field("saved_source", &self.saved_source)
            .finish_non_exhaustive()
    }
}

impl Default for AppOptions {
    fn default() -> Self {
        Self {
            demo: false,
            dev: false,
            valuation_date: None,
            clock: system_clock(),
            source_override: None,
            saved_source: SavedSourcePolicy::Honour,
            secrets: std::collections::BTreeMap::new(),
            demo_prices: providers::DemoPrices::default(),
            remember_underlying: true,
        }
    }
}

/// The active source and the book read from it, published as one atomic
/// value.
///
/// A source change replaces both together. Anything that reports the two
/// side by side — `GET /api/v1/trades/source`'s counts, and
/// `GET /api/v1/config`'s `resolved` block — takes this whole struct once, so
/// a source is never shown with another source's trade counts.
#[derive(Debug)]
pub struct Published {
    pub source: Arc<ActiveSource>,
    pub book: Arc<BookState>,
}

/// One SSE-worthy thing that happened to the book.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerEvent {
    /// `trades_changed`, with the `reason` the API freezes.
    TradesChanged { reason: TradesChangedReason },
}

/// Why the book on screen just changed — `docs/IPC.md`'s frozen
/// `trades_changed` payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TradesChangedReason {
    /// A fetch: a scheduled `[trades] poll_secs` tick, or the background
    /// refetch a cache-first boot schedules for itself.
    Fetch,
    /// A source change applying itself, a clear falling back, or
    /// `POST /api/v1/reload`.
    Reload,
    /// The active underlying changed ([`AppState::set_underlying`]): the same
    /// book, seen through another symbol. Followed by a `snapshot`.
    Underlying,
}

/// The book, the underlying group it is being looked at through, and
/// everything derived from the two that does not depend on prices.
///
/// `book` is always the **whole** book, every symbol; `positions` and
/// `contracts` hold the active group only, because one market prices one
/// group. Carrying `underlying` here is what makes the symbol and the trades
/// shown under it one atomic publish.
#[derive(Debug)]
pub struct BookState {
    pub book: Book,
    /// The active group: `SPX` (whose products are SPX and XSP), or a stock.
    pub underlying: String,
    /// Pricing-side positions of the active group, keyed by trade id, in book
    /// order.
    pub positions: BTreeMap<String, Position>,
    /// Every open, unexpired contract of the active group — the quote
    /// universe.
    pub contracts: Vec<OptionContract>,
    /// Each trade's group, by trade id — see [`trade_groups`].
    groups: Arc<BTreeMap<String, String>>,
    pub loaded_at: DateTime<Utc>,
}

/// One group's trades in the whole book.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupCounts {
    pub symbol: String,
    pub open: usize,
    pub closed: usize,
}

/// The group of `assembled` as its own legs tell it: a held or expired leg,
/// else an order's, else a held unit's. `None` for a trade that kept no contract at all (a fully
/// closed one from a Legs table).
fn group_from_legs(assembled: &AssembledTrade) -> Option<&str> {
    let position = &assembled.position;
    position
        .legs
        .iter()
        .map(|leg| &leg.contract)
        .chain(position.expired_legs.iter().map(|leg| &leg.contract))
        .chain(
            assembled
                .trade
                .orders
                .iter()
                .flat_map(|order| order.legs.iter().map(|(contract, _)| contract)),
        )
        .map(|contract| contract.underlying.as_str())
        .chain(position.units.iter().map(|unit| unit.underlying.as_str()))
        .next()
        .map(group_of)
}

impl BookState {
    /// `book` seen through the group `underlying`.
    fn from_book(book: Book, underlying: &str, groups: Arc<BTreeMap<String, String>>) -> Self {
        let mut state = Self {
            book,
            underlying: underlying.to_string(),
            positions: BTreeMap::new(),
            contracts: Vec::new(),
            groups,
            loaded_at: Utc::now(),
        };
        let mut positions = BTreeMap::new();
        let mut contracts: Vec<OptionContract> = Vec::new();
        for assembled in state.book.trades.iter().filter(|t| state.is_active(t)) {
            let legs: Vec<PositionLeg> = assembled
                .position
                .legs
                .iter()
                .map(|leg| PositionLeg {
                    contract: leg.contract.clone(),
                    qty: leg.qty,
                    multiplier: leg.contract.multiplier,
                    avg_cost: leg.avg_cost,
                })
                .collect();
            contracts.extend(legs.iter().map(|l| l.contract.clone()));
            positions.insert(
                assembled.trade.id.clone(),
                Position {
                    id: assembled.trade.id.clone(),
                    legs,
                    net_cash_flow: assembled.position.net_cash_flow,
                    fees: assembled.position.fees_total(),
                    units: assembled
                        .position
                        .units
                        .iter()
                        .map(|unit| UnitLeg {
                            underlying: unit.underlying.clone(),
                            qty: unit.qty,
                            avg_cost: unit.avg_cost,
                        })
                        .collect(),
                },
            );
        }
        contracts.sort();
        contracts.dedup();
        state.positions = positions;
        state.contracts = contracts;
        state
    }

    /// The same book through another group. No file and no network: every
    /// trade is already here.
    fn through(&self, underlying: &str) -> Self {
        Self {
            loaded_at: self.loaded_at,
            ..Self::from_book(self.book.clone(), underlying, Arc::clone(&self.groups))
        }
    }

    /// The group `assembled` belongs to. A trade nothing says a symbol about
    /// counts as SPX's, so it is never lost from every view.
    #[must_use]
    pub fn group_of_trade<'a>(&'a self, assembled: &'a AssembledTrade) -> &'a str {
        self.groups
            .get(&assembled.trade.id)
            .map(String::as_str)
            .or_else(|| group_from_legs(assembled))
            .unwrap_or(DEFAULT_UNDERLYING)
    }

    #[must_use]
    pub fn is_active(&self, assembled: &AssembledTrade) -> bool {
        self.group_of_trade(assembled) == self.underlying
    }

    /// The active group's open trades, in book order.
    pub fn active_open(&self) -> impl Iterator<Item = &AssembledTrade> {
        self.book.open_trades().filter(|t| self.is_active(t))
    }

    /// The active group's closed trades, in book order.
    pub fn active_closed(&self) -> impl Iterator<Item = &AssembledTrade> {
        self.book.closed_trades().filter(|t| self.is_active(t))
    }

    /// Every group in the whole book with its trade counts: SPX first, then
    /// alphabetical. SPX and the active group are always listed, at zero when
    /// the book holds nothing on them.
    #[must_use]
    pub fn underlyings(&self) -> Vec<GroupCounts> {
        let mut counts: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
        counts.insert(DEFAULT_UNDERLYING, (0, 0));
        counts.entry(&self.underlying).or_default();
        for assembled in &self.book.trades {
            let entry = counts.entry(self.group_of_trade(assembled)).or_default();
            if assembled.is_open() {
                entry.0 += 1;
            } else {
                entry.1 += 1;
            }
        }
        let mut out: Vec<GroupCounts> = counts
            .into_iter()
            .map(|(symbol, (open, closed))| GroupCounts {
                symbol: symbol.to_string(),
                open,
                closed,
            })
            .collect();
        out.sort_by_key(|group| group.symbol != DEFAULT_UNDERLYING);
        out
    }

    /// The 404 for a trade id [`BookState::positions`] does not hold — which
    /// says where to find it when it is on another group.
    fn unknown_trade(&self, id: &str) -> ApiError {
        ApiError::not_found(match self.book.get(id) {
            Some(assembled) if !self.is_active(assembled) => {
                let group = self.group_of_trade(assembled);
                format!("trade \"{id}\" is on {group}; switch to {group} to see it")
            }
            _ => format!("no trade with id `{id}`"),
        })
    }

    /// The pricing positions for a set of trade ids, in the order given.
    ///
    /// Unknown ids are reported rather than silently dropped: a stale
    /// selection in the SPA's `localStorage` should say so, not quietly draw a
    /// smaller graph.
    pub fn select(&self, ids: &[String]) -> Result<Vec<Position>, ApiError> {
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let position = self
                .positions
                .get(id)
                .ok_or_else(|| self.unknown_trade(id))?;
            out.push(position.clone());
        }
        Ok(out)
    }

    /// `positions` with every book trade's **expired** legs settled into its
    /// cash: `net_cash_flow += Σ settlement × qty × multiplier`, at the
    /// settlement `marks` gives (none ⇒ 0, as the dashboard's P&L values it).
    ///
    /// The engine only ever sees open legs, so this is how an expired leg
    /// reaches the risk graph and the what-if — as banked cash, the way a
    /// cash-settled index option ends: on every include-realized line, flat
    /// across the price axis, and on no open-only line. That keeps the
    /// `t0`-at-spot invariant with the dashboard's `pnl_total` (and
    /// `pnl_open`) whatever an expired leg settled at. A position that is
    /// not a book trade (the model) is left alone.
    #[must_use]
    pub fn with_settlements(
        &self,
        mut positions: Vec<Position>,
        marks: &dyn MarkSource,
    ) -> Vec<Position> {
        for position in &mut positions {
            let Some(assembled) = self.book.get(&position.id) else {
                continue;
            };
            for leg in &assembled.position.expired_legs {
                if let Some(settled) = marks.settlement(&leg.contract) {
                    position.net_cash_flow += settled.price
                        * Decimal::from(leg.qty)
                        * Decimal::from(leg.contract.multiplier);
                }
            }
        }
        positions
    }

    /// Every open trade's position in the active group, in book order.
    #[must_use]
    pub fn open_positions(&self) -> Vec<Position> {
        self.active_open()
            .filter_map(|t| self.positions.get(&t.trade.id).cloned())
            .collect()
    }
}

/// How long [`AppState::roll_valuation_date`] waits after a failed re-read
/// before it tries the trade source again.
pub const ROLL_RETRY: chrono::Duration = chrono::Duration::minutes(5);

/// Quotes keyed by TOS code, so a leg can find its own without a linear scan
/// — plus, once [`QuoteIndex::with_closes`] has attached them, the ledgers of
/// closes an expired contract settles against.
///
/// The third field is time travel's cut-off: looking at a past instant, a
/// ledger serves no print seen after it
/// ([`DailyCloses::print_at`](crate::closes::DailyCloses::print_at)).
#[derive(Debug, Default)]
pub struct QuoteIndex(
    BTreeMap<String, OptionQuote>,
    Option<Arc<Closes>>,
    Option<DateTime<Utc>>,
);

impl QuoteIndex {
    #[must_use]
    pub fn of(snapshot: &MarketSnapshot) -> Self {
        Self(
            snapshot
                .quotes
                .iter()
                .map(|q| (q.contract.to_tos_code(), q.clone()))
                .collect(),
            None,
            None,
        )
    }

    /// Attach the close ledgers [`ModelMarks::settlement`] values an expired
    /// leg against when no quote says what it settled at.
    #[must_use]
    pub fn with_closes(mut self, closes: Arc<Closes>) -> Self {
        self.1 = Some(closes);
        self
    }

    /// Read the ledger as of `cutoff` (time travel's instant; `None` = live):
    /// a print seen after it is a fact from the future and is not served.
    #[must_use]
    pub fn until(mut self, cutoff: Option<DateTime<Utc>>) -> Self {
        self.2 = cutoff;
        self
    }

    /// The cut-off [`QuoteIndex::until`] set, if any.
    #[must_use]
    pub fn cutoff(&self) -> Option<DateTime<Utc>> {
        self.2
    }

    /// `underlying`'s level recorded for `date` (and whether it is that
    /// session's close), when the ledgers are attached and hold one usable at
    /// the cut-off — see
    /// [`DailyCloses::print_at`](crate::closes::DailyCloses::print_at).
    #[must_use]
    pub fn close_on(&self, underlying: &str, date: NaiveDate) -> Option<ClosePrint> {
        self.1
            .as_ref()
            .and_then(|closes| closes.for_underlying(underlying).print_at(date, self.2))
    }

    /// The quote filed under exactly this contract's code — for an XSP
    /// contract, XSP's own quote. Which quote a contract is *priced* off is
    /// [`PricedMarket::quote_for`]'s to say.
    #[must_use]
    pub fn get(&self, contract: &OptionContract) -> Option<&OptionQuote> {
        self.0.get(&contract.to_tos_code())
    }

    /// The quote of the contract that stands for `contract`, in `contract`'s
    /// own terms.
    ///
    /// A contract with no [pricing proxy](OptionContract::pricing_proxy) is
    /// [`QuoteIndex::get`]. A proxied one (XSP) looks its SPXW proxy up and
    /// returns a copy re-filed under `contract`, with `bid`/`ask`/`last`/`mark`
    /// scaled by the proxy ratio (÷ 10, exact in `Decimal`), the vol hint
    /// kept, and the proxy's `greeks_hint`, `volume` and `open_interest`
    /// dropped — they describe the SPX contract, not this one. Provider
    /// greeks still reach an XSP leg: `wingspan_pricing::displayed` looks
    /// them up through the pricing proxy and scales them there
    /// ([`PricedMarket::provider_greeks`]), so nothing here carries them.
    #[must_use]
    pub fn proxy_quote(
        &self,
        contract: &OptionContract,
    ) -> Option<std::borrow::Cow<'_, OptionQuote>> {
        let Some((_, ratio)) = index_proxy(&contract.underlying) else {
            return self.get(contract).map(std::borrow::Cow::Borrowed);
        };
        let proxy = self.get(&contract.proxy_contract())?;
        let ratio = Decimal::from(ratio);
        let scale = |price: Option<Decimal>| price.map(|p| (p / ratio).normalize());
        Some(std::borrow::Cow::Owned(OptionQuote {
            contract: contract.clone(),
            bid: scale(proxy.bid),
            ask: scale(proxy.ask),
            last: scale(proxy.last),
            mark: scale(proxy.mark),
            iv_hint: proxy.iv_hint,
            greeks_hint: None,
            as_of: proxy.as_of,
            volume: None,
            open_interest: None,
        }))
    }
}

/// A snapshot with its forwards calibrated, its IVs solved and its quotes
/// indexed — recomputed only when the snapshot itself changes.
#[derive(Debug)]
pub struct PricedMarket {
    pub snapshot: Arc<MarketSnapshot>,
    pub market: Market,
    pub quotes: QuoteIndex,
    /// The provider greeks the *displayed* (now) greeks take over from the
    /// model — `Some` iff the effective greeks mode is `thetadata` AND the
    /// snapshot's options came from Theta Data ([`provider_greeks_for`]).
    /// Never read by the risk graph, what-ifs or T+n: those stay modeled.
    pub provider_greeks: Option<ProviderGreeks>,
}

/// The displayed-greeks rule's gate: provider greeks are authoritative only
/// when the user asked for Theta Data's (`mode`) **and** the quotes behind
/// the numbers came from Theta Data (`source`, the snapshot's
/// `option_source` or a chain's `source`, live or history). The cache, the
/// statement and every other rung are always computed — their quotes carry
/// no Theta Data greeks, and a cached hint would be a stale one. Within a
/// Theta Data answer the rule is per greek and per contract
/// (`wingspan_pricing::displayed`): a greek the quote does not carry (gamma
/// on Options Standard) stays computed.
#[must_use]
pub fn provider_greeks_for(
    mode: GreeksMode,
    source: &str,
    quotes: &[OptionQuote],
) -> Option<ProviderGreeks> {
    (mode == GreeksMode::ThetaData && source == provider::THETADATA)
        .then(|| ProviderGreeks::from_quotes(quotes))
}

/// The proxy root an XSP leg or chain with no price of its own is priced
/// from — the one value `priced_from` takes.
pub const PROXY_ROOT: &str = "SPXW";

impl PricedMarket {
    /// The quote `contract` is priced off, in `contract`'s own terms: its own
    /// when the solve used it ([`Valuation::own_product`]) — volume, open
    /// interest and hints included — else, for an XSP contract, its SPXW
    /// proxy's ÷ 10 ([`QuoteIndex::proxy_quote`]).
    ///
    /// A contract past its settlement has no solved point; its own quote
    /// still counts when it was stamped at or after that instant, the rule
    /// [`PricedMarket::settlement`] values it by.
    #[must_use]
    pub fn quote_for(
        &self,
        contract: &OptionContract,
    ) -> Option<std::borrow::Cow<'_, OptionQuote>> {
        if self.is_proxy_priced(contract) {
            self.quotes.proxy_quote(contract)
        } else {
            self.quotes.get(contract).map(std::borrow::Cow::Borrowed)
        }
    }

    /// Whether `contract` is a proxied product's (XSP) that this market
    /// prices through its proxy rather than off its own quote.
    #[must_use]
    pub fn is_proxy_priced(&self, contract: &OptionContract) -> bool {
        contract.is_proxied()
            && self.market.valuation().own_product(contract).is_none()
            && post_settlement_mark(self.quotes.get(contract), contract).is_none()
    }

    /// `Some("SPXW")` exactly when [`PricedMarket::is_proxy_priced`]: the
    /// wire's `priced_from`.
    #[must_use]
    pub fn priced_from(&self, contract: &OptionContract) -> Option<&'static str> {
        self.is_proxy_priced(contract).then_some(PROXY_ROOT)
    }

    /// The valuation every route prices through: the market's, with this
    /// market's settlement ladder ([`PricedMarket::settlement`]) valuing any
    /// contract already settled at the snapshot instant — an expired leg's
    /// rule extended to one that settled earlier today (an SPX AM monthly
    /// after 09:30 ET, an SPXW/XSP leg after the close).
    #[must_use]
    pub fn valuation(&self) -> Valuation<'_> {
        self.market.valuation().with_settlements(self)
    }

    /// Marks for `wingspan-core`'s P&L that agree with the risk graph by
    /// construction. See the module docs.
    #[must_use]
    pub fn marks(&self, today: NaiveDate) -> ModelMarks<'_> {
        ModelMarks {
            priced: self,
            valuation: self.valuation(),
            today,
        }
    }

    /// What a contract that has settled — expired on an earlier date, or
    /// past its settlement instant today — settled at, on the best evidence
    /// there is:
    ///
    /// 1. a quote's mark for the contract itself — else, for XSP, its proxy's
    ///    ÷ the ratio — when the snapshot carries one stamped **at or after**
    ///    the settlement instant — a quote from before it is a pre-settlement
    ///    mark with time value in it, and the recorded close is preferred;
    /// 2. for XSP, intrinsic against XSP's **own** close when a final one is on
    ///    file for the expiry date: that print is what it settles to;
    /// 3. else intrinsic against the SPX level recorded for its expiry date
    ///    ([`Closes`]), through the pricing proxy (XSP: `intrinsic(SPX
    ///    close, 10 K) ÷ 10`). For a PM-settled contract a **final** entry
    ///    (seen at or after that day's close) *is* the settlement print; an
    ///    entry recorded before the close (the app was quit mid-session, or
    ///    it is still that session) is only the last level seen, so it
    ///    stands in as an estimate and says so. For an AM-settled one the
    ///    official SET is not available, so even the close is an estimate and
    ///    says so;
    /// 4. else intrinsic against the current SPX level, an estimate that
    ///    says so;
    /// 5. else nothing (no spot either): core values the leg at 0 and warns.
    ///
    /// A stock's contract walks the same ladder on the stock's own closes and
    /// price.
    #[must_use]
    pub fn settlement(&self, contract: &OptionContract) -> Option<Settled> {
        // Step 1 is `SettledMarks::from_quotes`'s rule exactly: stamped at or
        // after the settlement instant, and a mark that is not negative.
        let proxied = self.quotes.proxy_quote(contract);
        if let Some(mark) = post_settlement_mark(self.quotes.get(contract), contract)
            .or_else(|| post_settlement_mark(proxied.as_deref(), contract))
        {
            return Some(Settled {
                price: mark,
                estimated_against: None,
            });
        }
        let (proxy, _) = contract.pricing_proxy();
        let index = proxy.underlying.clone();
        let noun = if is_index(&index) { "level" } else { "price" };
        let ratio = index_proxy(&contract.underlying).map_or(Decimal::ONE, |(_, r)| r.into());
        let intrinsic = |level: Decimal| {
            let inside = match contract.right {
                Right::Call => level - proxy.strike,
                Right::Put => proxy.strike - level,
            };
            (inside.max(Decimal::ZERO) / ratio).normalize()
        };
        let level = |value: f64| {
            Decimal::from_f64(value)
                .filter(|_| value.is_finite() && value > 0.0)
                .map(|d| d.round_dp(2))
        };
        if contract.is_proxied() {
            let own = self
                .quotes
                .close_on(&contract.underlying, contract.expiry)
                .filter(|print| print.is_final)
                .and_then(|print| level(print.level));
            if let Some(close) = own {
                let inside = match contract.right {
                    Right::Call => close - contract.strike,
                    Right::Put => contract.strike - close,
                };
                return Some(Settled {
                    price: inside.max(Decimal::ZERO).normalize(),
                    estimated_against: None,
                });
            }
        }
        if let Some(print) = self.quotes.close_on(&index, contract.expiry) {
            if let Some(close) = level(print.level) {
                let expiry = contract.expiry;
                return Some(Settled {
                    price: intrinsic(close),
                    estimated_against: match (print.is_final, contract.settlement) {
                        (true, Settlement::Pm) => None,
                        (true, Settlement::Am) => Some(format!(
                            "the {index} close of {close:.2} on {expiry} (an estimate of \
                             the AM settlement value, SET)"
                        )),
                        (false, settlement) => {
                            // A timed entry was seen before the close; an
                            // old bare level carries no time, so nothing is
                            // known either way and the sentence says so.
                            let when = print.seen.map_or_else(
                                || {
                                    ", which may not be the closing print (recorded \
                                     before closes carried a time)"
                                        .to_owned()
                                },
                                |seen| {
                                    format!(
                                        " at {} ET, which is not the closing print",
                                        seen.with_timezone(&chrono_tz::America::New_York)
                                            .format("%H:%M")
                                    )
                                },
                            );
                            let am = match settlement {
                                Settlement::Am => {
                                    "; even the close is only an estimate of the AM \
                                     settlement value, SET"
                                }
                                Settlement::Pm => "",
                            };
                            Some(format!(
                                "the last {index} {noun} recorded on {expiry}, {close:.2}{when}{am}"
                            ))
                        }
                    },
                });
            }
        }
        // Another symbol's level says nothing about this contract.
        let spot =
            level(self.market.spot).filter(|_| self.snapshot.spot.symbol == proxy.underlying)?;
        Some(Settled {
            price: intrinsic(spot),
            estimated_against: Some(format!("the current {index} {noun} {spot:.2}")),
        })
    }
}

/// `quote`'s mark when it was stamped at or after `contract`'s settlement
/// instant and is not negative — `SettledMarks::from_quotes`'s rule.
fn post_settlement_mark(quote: Option<&OptionQuote>, contract: &OptionContract) -> Option<Decimal> {
    let instant = contract.expiry_instant().with_timezone(&Utc);
    quote
        .filter(|q| q.as_of >= instant)
        .and_then(|q| q.mark)
        .filter(|m| !m.is_sign_negative())
}

impl wingspan_pricing::valuation::SettlementSource for PricedMarket {
    fn settled_value(&self, contract: &OptionContract) -> Option<f64> {
        self.settlement(contract).and_then(|s| s.price.to_f64())
    }
}

/// [`MarkSource`] backed by the pricing models.
#[derive(Debug)]
pub struct ModelMarks<'a> {
    priced: &'a PricedMarket,
    valuation: Valuation<'a>,
    today: NaiveDate,
}

impl MarkSource for ModelMarks<'_> {
    fn mark(&self, contract: &OptionContract) -> Option<Decimal> {
        if contract.expiry < self.today {
            // An expired contract's settlement is a fact about the day it
            // expired, not about today's surface: never model it.
            return self.settlement(contract).map(|s| s.price);
        }
        // A contract settled earlier today is valued by the same ladder,
        // through the valuation (`PricedMarket::valuation`), so this mark and
        // the risk graph's T+0 line agree.
        let value = self.valuation.value_now(contract);
        if !value.is_finite() {
            return None;
        }
        Decimal::from_f64(value).map(|d| d.round_dp(6))
    }

    /// [`PricedMarket::settlement`].
    fn settlement(&self, contract: &OptionContract) -> Option<Settled> {
        self.priced.settlement(contract)
    }

    /// The level the risk graph's unit lines go through at spot.
    fn unit_mark(&self, underlying: &str) -> Option<Decimal> {
        // Another symbol's level says nothing about this one.
        if self.priced.snapshot.spot.symbol != group_of(underlying) {
            return None;
        }
        let value = self.valuation.unit_value_now(underlying);
        Decimal::from_f64(value)
            .filter(|_| value.is_finite())
            .map(|d| d.round_dp(6))
    }
}

/// What [`AppState::commit_model_legs`] is asked to do. The legs are already
/// validated, netted and priced; the file is the one thing still unread.
#[derive(Debug, Clone)]
pub struct CommitJob {
    /// The model account the caller believes is active; a commit is refused
    /// when the active account is any other.
    pub account_id: String,
    pub legs: Vec<JobLeg>,
    pub trade_ids: Vec<String>,
    pub new_trade_name: Option<String>,
    pub dry_run: bool,
}

/// One netted leg of a [`CommitJob`]; `price: None` is "book at the current
/// mark" (a settlement for an expired contract), which the `price_missing`
/// callback of
/// [`AppState::commit_model_legs`] supplies once the file has been planned
/// against well enough to know the request itself is sound.
#[derive(Debug, Clone, PartialEq)]
pub struct JobLeg {
    /// An option contract, or units of the underlying itself.
    pub contract: Instrument,
    pub qty: i32,
    pub price: Option<Decimal>,
}

/// What a commit planned (and, when `committed`, wrote).
#[derive(Debug, Clone)]
pub struct CommitDone {
    pub account: crate::accounts::ModelAccount,
    pub plan: wingspan_core::commit::CommitPlan,
    /// The netted legs with the price each was booked at, and where that
    /// price came from.
    pub priced: Vec<(
        wingspan_core::commit::CommitLeg,
        crate::dto::CommitPriceSource,
    )>,
    /// The date written as `Opened` / `Closed`.
    pub today: NaiveDate,
    pub committed: bool,
}

/// [`wingspan_core::commit::CommitError`] on the wire. `travelling` is the
/// selected instant when the commit was made while looking at the past —
/// the only time the later-activity refusal can happen, and what its
/// sentence names.
fn commit_problem(
    err: wingspan_core::commit::CommitError,
    travelling: Option<DateTime<Utc>>,
) -> ApiError {
    use crate::error::ErrorKind;
    use wingspan_core::commit::CommitError;
    match err {
        CommitError::NotFound(detail) => ApiError::not_found(detail),
        CommitError::Invalid(detail) => {
            ApiError::new(ErrorKind::Unprocessable, "invalid-commit", detail)
        }
        CommitError::Header(detail) => {
            ApiError::new(ErrorKind::Unprocessable, "invalid-trade-source", detail)
        }
        CommitError::Verify(detail) => ApiError::internal(detail),
        CommitError::LaterActivity { latest } => {
            let when = travelling.map_or_else(
                || "the commit time".to_owned(),
                crate::travel::new_york_label,
            );
            ApiError::new(
                ErrorKind::Unprocessable,
                "invalid-commit",
                format!(
                    "this account has activity after {when} (latest: {latest}); go to that \
                     time or later, or to Live, to commit"
                ),
            )
        }
    }
}

/// The account file's bytes, after checking that it is what the registry
/// says it is: a regular file (not a symlink) directly inside the accounts
/// directory, within the Legs size limit.
fn read_account_file(state_dir: &Path, path: &Path) -> Result<Vec<u8>, ApiError> {
    use crate::error::ErrorKind;
    let invalid =
        |detail: String| ApiError::new(ErrorKind::Unprocessable, "invalid-trade-source", detail);
    let meta = std::fs::symlink_metadata(path)
        .map_err(|err| invalid(format!("{}: not a file I can read ({err})", path.display())))?;
    if !meta.file_type().is_file() || !crate::accounts::is_in_accounts_dir(state_dir, path) {
        return Err(invalid(format!(
            "{} is not the account's own file; nothing was written",
            path.display()
        )));
    }
    if meta.len() > source::MAX_CSV_BYTES as u64 {
        return Err(invalid(format!(
            "{} is over the {} byte limit for a Legs CSV",
            path.display(),
            source::MAX_CSV_BYTES
        )));
    }
    std::fs::read(path)
        .map_err(|err| invalid(format!("{}: not a file I can read ({err})", path.display())))
}

/// Everything an HTTP handler needs.
pub struct AppState {
    pub config: Arc<Config>,
    pub options: AppOptions,
    pub params: PricingParams,
    /// The source in force **and** the book read from it, swapped as one
    /// value.
    ///
    /// Two `ArcSwap`s would be two stores, and a reader between them would see
    /// the new source with the old trade counts — exactly the pair
    /// `GET /trades/source` and `GET /config` publish side by side. One store
    /// makes that impossible rather than merely brief.
    published: ArcSwap<Published>,
    /// The source the user chose (before it is built into a live
    /// [`TradeSource`]). `None` means the config default or the demo book is
    /// in charge, or that there is no book at all.
    saved: ArcSwapOption<SavedSource>,
    /// Serialises the source changes against each other: two clients racing
    /// must not interleave "persist", "swap the chosen source" and "reload".
    source_change: tokio::sync::Mutex<()>,
    /// Serialises the loads themselves, which the poll task and
    /// `POST /reload` can start at any moment — including in the middle of a
    /// source change. `tokio`'s own `Mutex`, not `std`'s: the load behind it
    /// is `async` (a sheet fetch awaits the network), and a `std::sync`
    /// guard cannot be held across an `.await` at all.
    reload_lock: tokio::sync::Mutex<()>,
    /// Why the active source's last read is worth a sentence, when it is:
    /// a dropped saved record, a sheet served from cache, or nothing at all
    /// when the last load was an ordinary success.
    ///
    /// Set by whichever load last ran, so a saved source that goes bad
    /// *after* boot is reported on the reload that finds it rather than only
    /// on the next restart.
    source_note: ArcSwapOption<String>,
    /// The digest of the last successfully loaded source, so
    /// [`AppState::refetch`] can tell "nothing changed" from "the sheet was
    /// edited" without diffing the book itself. `None` for a source with no
    /// text to digest, or when nothing has loaded yet.
    last_digest: Mutex<Option<String>>,
    /// Set when a cache-first boot published a stale book: the source
    /// refresher's first job is a fetch, not a sleep. Cleared by whichever
    /// [`AppState::refetch`] runs first.
    fetch_due: AtomicBool,
    pub market: Arc<MarketService>,
    /// The active underlying as it is persisted, and the recently used ones.
    recent_underlyings: Mutex<active_underlying::Record>,
    /// Serialises [`AppState::set_model_contracts`] calls against each other.
    /// Without it two registrations racing could each set the extras and then
    /// publish their refreshes in the opposite order, leaving the snapshot on
    /// screen without the later set's contracts until the next scheduled tick.
    model_contracts: tokio::sync::Mutex<()>,
    /// The Model tab's registered contracts **as the model named them** —
    /// sorted, deduplicated and *not* proxied, unlike the market's extra
    /// universe (which holds an XSP leg as its SPXW proxy). The XSP chain's
    /// whole-strike filter keeps a fractional row only for a contract on this
    /// list or in the book, so a modeled SPXW P7725 never pins an unlisted
    /// XSP P772.5.
    model_raw: ArcSwap<Vec<OptionContract>>,
    /// A snapshot receiver held for the life of the process.
    ///
    /// `tokio::sync::watch::Sender::send` fails when the last receiver has
    /// been dropped — and, crucially, leaves the stored value untouched. The
    /// market service publishes into such a channel, so without one live
    /// receiver here the very first snapshot would never become the channel's
    /// current value and an SSE client connecting later would sit silent until
    /// the next refresh. Holding one costs nothing and keeps the channel warm.
    _snapshots: tokio::sync::watch::Receiver<Option<Arc<MarketSnapshot>>>,
    statement: Arc<ReloadableStatementIv>,
    cache: Arc<wingspan_marketdata::CachedSnapshot>,
    closes: Arc<Closes>,
    /// When [`AppState::roll_valuation_date`] last tried a re-read that
    /// failed, so an unreachable source is retried every
    /// [`ROLL_RETRY`] rather than fetched on every market tick.
    roll_failed_at: std::sync::Mutex<Option<DateTime<Utc>>>,
    priced: ArcSwapOption<PricedMarket>,
    events: broadcast::Sender<ServerEvent>,
    pub schwab: Option<Arc<Schwab>>,
    /// The tastytrade client, when `[tastytrade]` is enabled and configured —
    /// the desktop's `settings_read` and the Diagnostics card read its
    /// status, which costs no I/O.
    pub tastytrade: Option<Arc<Tastytrade>>,
    /// The Theta Data client, when `[thetadata]` is enabled (never in demo
    /// mode) — `settings_read` reads its status (no I/O) and Diagnostics may
    /// probe it.
    pub thetadata: Option<Arc<ThetaData>>,
    pub provider_notes: Vec<String>,
    pub started_at: DateTime<Utc>,
    /// The clock everything that values reads: [`AppOptions::clock`] (the
    /// present) until [`AppState::set_time`] pins it to a past instant.
    travel: Arc<TravelClock>,
    /// `travel`, as the `dyn Clock` handed to the chain, the market service
    /// and the rungs that value.
    clock: Arc<dyn Clock>,
    /// The provider registry, kept for the life of the app so a time change
    /// can build a history chain at any instant
    /// ([`ProviderRegistry::history_chain_at`]).
    registry: ProviderRegistry,
    /// The history sources, in registry order — asked directly for an
    /// expired leg's settlement close. Empty: time travel is unavailable.
    history: Vec<Arc<dyn HistorySource>>,
    /// The text behind the published book, so a time change re-assembles
    /// the book from memory — never from the network or the source. Written
    /// with every publish of a load (under [`AppState::reload_lock`]),
    /// untouched by a failed one.
    retained: Mutex<Option<Arc<Retained>>>,
    /// Held across every time-travel commit (pin, mode switch, publish) and
    /// by the close recorder while it decides whether a snapshot is live, so
    /// a historical intraday level can never be filed as a session's close
    /// by a recorder that read it just before the app went back to Live.
    /// A `std` mutex: never held across an `.await`.
    travel_gate: Mutex<()>,
}

/// One session's close from a history provider.
#[derive(Debug, Clone, PartialEq)]
struct BackfilledClose {
    underlying: String,
    date: NaiveDate,
    level: f64,
}

/// The longest a **live** load or switch waits for missing settlement closes.
/// Past it the legs concerned settle on an estimate that says so.
pub const LIVE_BACKFILL_CAP: std::time::Duration = std::time::Duration::from_secs(10);

/// The Legs text behind a published book, with what it was parsed as and
/// the label its rows were assembled under — everything needed to assemble
/// the same rows again as of another instant ([`assemble`]).
#[derive(Debug)]
pub(crate) struct Retained {
    text: String,
    origin: RowOrigin,
    label: String,
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let published = self.published.load();
        f.debug_struct("AppState")
            .field("source_kind", &published.source.kind)
            .field("source_label", &published.source.label())
            .field("demo", &self.options.demo)
            .field("trades", &published.book.book.trades.len())
            .finish_non_exhaustive()
    }
}

/// Failure to start — always a sentence the user can act on.
#[derive(Debug, thiserror::Error)]
pub enum StartupError {
    #[error(transparent)]
    Config(#[from] crate::config::ConfigError),
}

/// What one call to [`resolve_source`] decided, and why.
///
/// This is the seam between "which source wins?" (pure, and unit-testable on
/// its own) and "how do we read it?" ([`read_source`], which needs the
/// network or the disk). `note` is the one sentence worth surfacing about
/// *this* resolution — a dropped saved record, most often — which flows
/// through to [`AppState::source_note`] on publish; it is not a permanent
/// boot fact the way a corrupt `trade_source.json` is.
struct Resolved {
    source: Option<Arc<dyn TradeSource>>,
    kind: SourceKind,
    chosen_at: Option<DateTime<Utc>>,
    note: Option<String>,
}

/// One loaded source, ready to publish.
struct LoadedSource {
    active: ActiveSource,
    book: Book,
    /// The digest of the bytes behind this book, when there were any to
    /// digest.
    digest: Option<String>,
    note: Option<String>,
    /// `true` when this load came from [`cache`] at boot: the source
    /// refresher's first job should be an immediate fetch rather than a
    /// sleep.
    fetch_due: bool,
    /// The text the book was assembled from, kept for time travel.
    retained: Option<Arc<Retained>>,
}

/// Each trade's underlying group, by trade id, from the rows behind the book.
///
/// A trade that closed keeps no contract once it is assembled, so its symbol
/// is read off its rows, through the same grouping that minted its id. Empty
/// without a text; [`BookState::group_of_trade`] then goes by the legs.
fn trade_groups(options: &AppOptions, retained: Option<&Retained>) -> BTreeMap<String, String> {
    let Some(retained) = retained else {
        return BTreeMap::new();
    };
    let (rows, _, _) = wingspan_core::sheet::parse_csv(&retained.text, retained.origin);
    wingspan_core::legs::trade_ids(&rows, valuation_date_for(options, None))
        .into_iter()
        .zip(&rows)
        .map(|(id, row)| (id, group_of(row.contract.underlying()).to_string()))
        .collect()
}

impl AppState {
    /// Load the book, wire the providers, and publish a first snapshot.
    ///
    /// The first refresh is awaited so that the very first `/trades` request
    /// already has prices; a failure there is *not* fatal (the app's whole
    /// point is to degrade honestly), it just leaves the market empty until
    /// the background loop succeeds. A failure to *read the trade source
    /// itself* is no longer fatal either — an unreachable sheet or a moved
    /// CSV file publishes an empty book with the reason in [`AppState::notes`]
    /// rather than refusing to start.
    pub async fn build(config: Config, options: AppOptions) -> Result<Arc<Self>, StartupError> {
        let config = Arc::new(config);
        let params = config.pricing.params();
        let state_dir = config.market.resolved_state_dir();

        // One-time boot facts, printed once and kept forever in
        // `provider_notes` — as opposed to `source_note`, which every
        // publish (this one included) recomputes.
        let mut boot_notes: Vec<String> = Vec::new();
        let saved = if options.saved_source == SavedSourcePolicy::Honour {
            match saved_source::read_saved(&state_dir) {
                Ok(saved) => saved,
                Err(reason) => {
                    boot_notes.push(format!(
                        "ignoring the saved trade source: {reason}; using the configured source"
                    ));
                    None
                }
            }
        } else {
            // Not read, not written, not removed: see [`SavedSourcePolicy`].
            None
        };
        boot_notes.extend(saved_source::legacy_root_note(&state_dir));
        boot_notes.extend(config.trades.deprecated_root_note());

        // The underlying the user was last on — but the demo, the CLI and
        // every other run that ignores the saved source start on SPX.
        let remembers = remembers_underlying(&options);
        let recorded = if remembers {
            active_underlying::read(&state_dir).unwrap_or_else(|reason| {
                boot_notes.push(format!(
                    "ignoring the remembered underlying: {reason}; starting on \
                     {DEFAULT_UNDERLYING}"
                ));
                None
            })
        } else {
            None
        }
        .unwrap_or_default();

        // A boot is always live: nothing about time travel is persisted.
        let resolved = resolve_source(&config, &options, saved.as_ref());
        let loaded = match read_source(&config, &options, &state_dir, &resolved, true, None).await {
            Ok(loaded) => loaded,
            Err(err) => {
                let detail = err.detail().to_string();
                boot_notes.push(detail.clone());
                let load_opts = load_options(&config, &options, None)?;
                LoadedSource {
                    active: ActiveSource {
                        // The reference resolved and the source built —
                        // only reading it failed — so a later reload or the
                        // poll task can still retry the very same source.
                        source: resolved.source.clone(),
                        kind: resolved.kind,
                        chosen_at: resolved.chosen_at,
                        fetched_at: None,
                        stale: false,
                        detail: Some(detail),
                        legs: 0,
                        rows_skipped: 0,
                    },
                    book: book::empty(&load_opts),
                    digest: None,
                    note: None,
                    fetch_due: false,
                    retained: None,
                }
            }
        };
        let groups = Arc::new(trade_groups(&options, loaded.retained.as_deref()));
        let book_state = Arc::new(BookState::from_book(loaded.book, &recorded.symbol, groups));

        // `options.clock` is the present. Everything that values reads the
        // travel clock wrapped around it; the network clients get the present
        // itself (`providers::build_with_clocks`).
        let base = options.clock.clone();
        let travel = Arc::new(TravelClock::new(base.clone()));
        let clock: Arc<dyn Clock> = travel.clone();

        // Demo prices are synthetic, so they get their own cache: a demo run
        // must never leave fixture marks behind for a real one to serve as
        // `cache`.
        let providers = if options.demo {
            providers::demo_with(&base, &clock, &state_dir.join("demo"), options.demo_prices)
        } else {
            providers::build_with_clocks(&config, &base, &clock, &options.secrets)
        };
        let Providers {
            registry,
            spot_order,
            option_order,
            schwab,
            tastytrade,
            thetadata,
            statement,
            cache,
            closes,
            history,
            notes,
        } = providers;
        // The provider tag exists so `diagnostics` can print each sentence in
        // its own row; the UI's flat list does not carry it.
        let mut notes: Vec<String> = notes.into_iter().map(|(_, note)| note).collect();
        for note in &boot_notes {
            tracing::warn!("{note}");
        }
        notes = boot_notes.into_iter().chain(notes).collect();

        let chain = registry
            .chain(&spot_order, &option_order)
            .with_clock(clock.clone());
        let refresh = RefreshConfig {
            refresh_open: config.market.refresh_open(),
            refresh_closed: config.market.refresh_closed(),
            pause_when_hidden: config.market.pause_when_hidden,
            pricing: params.clone(),
            underlying: recorded.symbol.clone(),
            ..RefreshConfig::default()
        };
        let market = Arc::new(
            MarketService::new(Arc::new(chain), refresh)
                .with_cache(cache.clone())
                .with_clock(clock.clone()),
        );
        market.set_universe(book_state.contracts.clone());

        let (events, _) = broadcast::channel(64);
        let snapshots = market.subscribe();
        let state = Arc::new(Self {
            config,
            options,
            params,
            published: ArcSwap::from_pointee(Published {
                source: Arc::new(loaded.active),
                book: book_state,
            }),
            saved: ArcSwapOption::new(saved.map(Arc::new)),
            source_change: tokio::sync::Mutex::new(()),
            reload_lock: tokio::sync::Mutex::new(()),
            source_note: ArcSwapOption::new(
                loaded
                    .note
                    .inspect(|note| tracing::warn!("{note}"))
                    .map(Arc::new),
            ),
            last_digest: Mutex::new(loaded.digest),
            retained: Mutex::new(loaded.retained),
            fetch_due: AtomicBool::new(loaded.fetch_due),
            market,
            recent_underlyings: Mutex::new(recorded),
            model_contracts: tokio::sync::Mutex::new(()),
            model_raw: ArcSwap::from_pointee(Vec::new()),
            _snapshots: snapshots,
            statement,
            cache,
            closes,
            roll_failed_at: std::sync::Mutex::new(None),
            priced: ArcSwapOption::empty(),
            events,
            schwab,
            tastytrade,
            thetadata,
            provider_notes: notes,
            started_at: Utc::now(),
            travel,
            clock,
            registry,
            history,
            travel_gate: Mutex::new(()),
        });
        // Whatever the cache seeded us with is a real print from some real
        // session: file it before solving, so a level that only the cache knew
        // about survives the next refresh overwriting the cache.
        if let Some(seed) = state.market.current().or_else(|| state.cache.snapshot()) {
            state.closes.record(&seed);
        }
        state.refresh_statement_source();
        state.backfill_loaded(&state.book()).await;
        if let Err(err) = state.market.refresh_once().await {
            tracing::warn!("first market refresh failed: {err}");
        }
        // File whatever level that refresh produced, so a run that spans the
        // close leaves tomorrow's statement something to calibrate against.
        if let Some(snapshot) = state.market.current() {
            state.observe_snapshot(&snapshot);
        }
        Ok(state)
    }

    /// The active underlying group (`SPX`, `AAPL`): what every per-trade view
    /// shows and what the market service quotes. Read off the published book,
    /// so it is never out of step with the trades beside it.
    #[must_use]
    pub fn underlying(&self) -> String {
        self.published.load().book.underlying.clone()
    }

    /// The non-SPX groups switched to, newest first.
    #[must_use]
    pub fn recent_underlyings(&self) -> Vec<String> {
        self.recent_underlyings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recent
            .clone()
    }

    #[must_use]
    pub fn book(&self) -> Arc<BookState> {
        Arc::clone(&self.published.load().book)
    }

    /// The active source — where the book came from, and how healthy that
    /// read currently is.
    #[must_use]
    pub fn source(&self) -> Arc<ActiveSource> {
        Arc::clone(&self.published.load().source)
    }

    /// Both at once, for the two routes that report a source *and* its
    /// counts.
    #[must_use]
    pub fn published(&self) -> Arc<Published> {
        self.published.load_full()
    }

    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<ServerEvent> {
        self.events.subscribe()
    }

    /// "Now", through the injected clock.
    ///
    /// Every sentence a renderer composes against a deadline the providers
    /// recorded has to read the time from here, or a test that winds the
    /// clock forward moves the deadline and not the sentence. It is also what
    /// every [`ActiveSource::fetched_at`] this module stamps comes from —
    /// never `Utc::now()` directly, so the contract dump stays byte-stable
    /// under a fixed clock.
    ///
    /// While travelling this is the selected instant: "now" for every
    /// valuation, DTE, settlement and commit. [`AppState::wall_now`] is the
    /// present.
    #[must_use]
    pub fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    /// The real present — [`AppOptions::clock`], the system clock or the
    /// pinned demo/`--as-of` instant — whatever instant the app is looking
    /// at. What a persisted timestamp (an account's creation, a source's
    /// `chosen_at`) and "is that in the future?" are measured against.
    #[must_use]
    pub fn wall_now(&self) -> DateTime<Utc> {
        self.travel.base().now()
    }

    /// The instant the app is looking at, while travelling; `None` when live.
    #[must_use]
    pub fn travelling_at(&self) -> Option<DateTime<Utc>> {
        self.travel.pinned()
    }

    /// Where the displayed greeks come from: `[thetadata] greeks` when
    /// `[thetadata]` is enabled (and this is not the demo, which has no
    /// Theta Data), else [`GreeksMode::Computed`]. Read per call from the
    /// config the state was built with — a Settings change rebuilds it.
    #[must_use]
    pub fn greeks_mode(&self) -> GreeksMode {
        if self.config.thetadata.enabled && !self.options.demo {
            self.config.thetadata.greeks
        } else {
            GreeksMode::Computed
        }
    }

    /// The history sources' names, in ladder order. Empty means time travel
    /// is unavailable: the date selection is disabled.
    #[must_use]
    pub fn history_names(&self) -> Vec<&'static str> {
        self.registry.history_names()
    }

    /// The first instant the history ladder can serve, when every source
    /// says ([`ProviderRegistry::history_earliest`]).
    #[must_use]
    pub fn history_earliest(&self) -> Option<DateTime<Utc>> {
        self.registry.history_earliest()
    }

    /// Everything worth telling the user about how this process started and
    /// what it is doing now: the provider notes, plus why the active source
    /// is not being read live (when it is not).
    ///
    /// The `app_config` command's `provider_notes` (and the devserver route
    /// behind it) and `wingspan-cli doctor` both read this rather than the
    /// fixed list, so a source that went stale after boot — or a saved
    /// source a later reload had to drop — still reaches the UI.
    #[must_use]
    pub fn notes(&self) -> Vec<String> {
        let mut notes = self.provider_notes.clone();
        if let Some(note) = self.source_note.load_full() {
            notes.push(note.as_ref().clone());
        }
        notes
    }

    /// The date DIT/DTE and "is this leg expired" are measured against: the
    /// New York date of the injected clock when the book was read (or the
    /// pinned date). See [`AppState::roll_valuation_date`] for how it moves.
    #[must_use]
    pub fn valuation_date(&self) -> NaiveDate {
        self.published.load().book.book.valuation_date
    }

    /// Whether the New York date has moved past the book's valuation date
    /// since the book was read. Never true under a pinned
    /// [`AppOptions::valuation_date`].
    #[must_use]
    ///
    /// Never true while travelling either: the book is pinned to the
    /// selected instant's date, and rolling it would re-read the source as
    /// of the present behind the trader's back.
    pub fn valuation_date_is_stale(&self) -> bool {
        self.options.valuation_date.is_none()
            && self.travel.pinned().is_none()
            && book::market_date(self.now()) > self.valuation_date()
    }

    /// Re-read the active source when the New York date has rolled past the
    /// book's valuation date, so the expired/open split, DIT and DTE follow
    /// the calendar instead of staying frozen at the date the book was read
    /// (`[trades] poll_secs` defaults to 0: nothing else re-reads it).
    ///
    /// `Ok(true)` when a re-read was published (`trades_changed { reason:
    /// "fetch" }`), `Ok(false)` when the date had not rolled or a failed
    /// re-read is backing off. A failed re-read keeps the previous book, as
    /// every reload does, and is tried again once [`ROLL_RETRY`] has passed
    /// — not on every tick, which would fetch the trade source over the
    /// network once per market refresh while it is unreachable.
    /// [`AppState::spawn_close_recorder`] calls this on every published
    /// market snapshot.
    pub async fn roll_valuation_date(&self) -> Result<bool, SourceError> {
        if !self.valuation_date_is_stale() {
            return Ok(false);
        }
        let now = self.now();
        let backing_off = self
            .roll_failed_at
            .lock()
            .ok()
            .and_then(|failed| *failed)
            .is_some_and(|failed| now < failed + ROLL_RETRY);
        if backing_off {
            return Ok(false);
        }
        tracing::info!(
            from = %self.valuation_date(),
            to = %book::market_date(now),
            "the market date rolled: re-reading the trade source"
        );
        let outcome = self.reload(TradesChangedReason::Fetch).await;
        if let Ok(mut failed) = self.roll_failed_at.lock() {
            *failed = outcome.is_err().then_some(now);
        }
        outcome.map(|_| true)
    }

    #[must_use]
    pub fn snapshot(&self) -> Option<Arc<MarketSnapshot>> {
        self.market.current()
    }

    /// The book and the market that prices it, read as one pair.
    ///
    /// A switch of underlying (or of instant) replaces both under
    /// `travel_gate`, one after the other; read separately, a request landing
    /// in between would price SPX legs on a stock's market. Only the two
    /// pointers are read under the gate — the solve is not.
    pub fn view(&self) -> (Arc<BookState>, Result<Arc<PricedMarket>, ApiError>) {
        let (book, current) = {
            let _gate = self
                .travel_gate
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            (self.book(), self.market.current_as_of())
        };
        (book, self.price(current))
    }

    /// The published book, read once any switch in progress has finished.
    #[must_use]
    pub fn settled_book(&self) -> Arc<BookState> {
        let _gate = self
            .travel_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.book()
    }

    /// The current snapshot, priced. Cached by snapshot identity.
    pub fn priced(&self) -> Result<Arc<PricedMarket>, ApiError> {
        self.price(self.market.current_as_of())
    }

    /// `current` as [`MarketService::current_as_of`] gave it, priced.
    ///
    /// The close ledger's cut-off is the instant the *snapshot* answers for,
    /// read with it as one value from the market service — never from the
    /// travel clock, which a switch moves before (going Live) or after
    /// (entering) the snapshot changes: read separately, a historical
    /// snapshot could be paired with no cut-off (settlements from its
    /// future) or with another instant's.
    fn price(
        &self,
        current: Option<(Arc<MarketSnapshot>, Option<DateTime<Utc>>)>,
    ) -> Result<Arc<PricedMarket>, ApiError> {
        let (snapshot, cutoff) = current.ok_or_else(|| {
            ApiError::no_market(self.market.last_error().map_or_else(
                || "no market snapshot yet".to_string(),
                |e| format!("no market snapshot yet: {e}"),
            ))
        })?;
        if let Some(current) = self.priced.load_full() {
            if Arc::ptr_eq(&current.snapshot, &snapshot) && current.quotes.cutoff() == cutoff {
                return Ok(current);
            }
        }
        let market = Market::from_snapshot(&snapshot, self.params.clone())
            .map_err(|e| ApiError::no_market(e.to_string()))?;
        let provider_greeks = provider_greeks_for(
            self.greeks_mode(),
            &snapshot.option_source,
            &snapshot.quotes,
        );
        let priced = Arc::new(PricedMarket {
            quotes: QuoteIndex::of(&snapshot)
                .with_closes(Arc::clone(&self.closes))
                .until(cutoff),
            snapshot,
            market,
            provider_greeks,
        });
        self.priced.store(Some(priced.clone()));
        Ok(priced)
    }

    /// `[market] state_dir`, resolved once here rather than at every call
    /// site.
    pub(crate) fn state_dir(&self) -> PathBuf {
        self.config.market.resolved_state_dir()
    }

    /// The sources worth one click in the trade-source dialog's "recent"
    /// list — see [`saved_source::recent`] for the pruning rules.
    #[must_use]
    pub fn recent_sources(&self) -> Vec<crate::saved_source::RecentEntry> {
        saved_source::recent(&self.state_dir())
    }

    /// The date a commit books at (`Opened` / `Closed`): the New York date
    /// of the selected instant while travelling, else the pinned valuation
    /// date, else the New York date of the injected clock. Not
    /// [`AppState::valuation_date`], which is the *published book's* date
    /// and lags until [`AppState::roll_valuation_date`] has run after
    /// midnight.
    #[must_use]
    pub fn today(&self) -> NaiveDate {
        valuation_date_for(&self.options, self.travel.pinned())
    }

    /// Whether `path` is a registered model account's own file — what the
    /// desktop's CSV admission gate asks, since Rust created it.
    #[must_use]
    pub fn is_account_file(&self, path: &Path) -> bool {
        crate::accounts::model_for_path(&self.state_dir(), path).is_some()
    }

    /// The registered model account the active source is, when it is one:
    /// a chosen CSV (never a `[trades]` default or the demo) whose path is a
    /// registry entry's own file. The one test every write goes through.
    #[must_use]
    pub fn active_model_account(&self) -> Option<crate::accounts::ModelAccount> {
        let active = self.source();
        if active.kind != SourceKind::Csv {
            return None;
        }
        crate::accounts::model_for_path(&self.state_dir(), &active.path()?)
    }

    /// Switch to the account `id` — `set_trade_source` with the request Rust
    /// already holds for it (a model account's path it built itself, a
    /// sheet's stored link, an import's known path). The active account is a
    /// no-op: nothing is re-read.
    ///
    /// 404 `not-found` for an id [`crate::accounts::entries`] does not list;
    /// otherwise fails exactly as [`AppState::set_source`] does.
    pub async fn select_account(self: &Arc<Self>, id: &str) -> Result<(), ApiError> {
        let entries = crate::accounts::entries(self);
        let entry = entries
            .iter()
            .find(|entry| entry.id == id)
            .ok_or_else(|| ApiError::not_found(format!("no account `{id}`")))?;
        if entry.active {
            return Ok(());
        }
        let request = entry
            .request
            .clone()
            .ok_or_else(|| ApiError::not_found(format!("no account `{id}`")))?;
        self.set_source(request)
            .await
            .map_err(|err| err.api_error())
    }

    /// Plan — and, unless `job.dry_run`, write — a commit into the active
    /// model account's own file.
    ///
    /// Holds [`AppState::source_change`] for the whole call, so the account
    /// cannot be switched away from, nor another commit start, between
    /// reading the file and the reload that follows the write. The file is
    /// planned against its **current bytes on disk** under
    /// [`source::MAX_CSV_BYTES`], not the published book.
    ///
    /// A real commit: re-checks that the target is the registry's own
    /// regular file inside `<state_dir>/accounts/` (no symlink), keeps the
    /// previous bytes as `<slug>.csv.bak`, replaces `<slug>.csv` atomically,
    /// then re-reads the book exactly as [`AppState::reload`] does (the cache
    /// refreshed, the quote universe and `trades_changed { reload }`
    /// following) and asks for a refresh.
    pub async fn commit_model_legs<F>(
        &self,
        job: CommitJob,
        price_missing: F,
    ) -> Result<CommitDone, ApiError>
    where
        F: FnOnce(&[Instrument]) -> Result<Vec<(Decimal, crate::dto::CommitPriceSource)>, ApiError>,
    {
        let _guard = self.source_change.lock().await;
        // The legs were checked against the active underlying before this
        // lock was held; a switch in between would price them on another
        // symbol's market.
        let active = self.underlying();
        if let Some(leg) = job
            .legs
            .iter()
            .find(|leg| group_of(leg.contract.underlying()) != active)
        {
            return Err(crate::service::wrong_underlying(
                match leg.contract {
                    Instrument::Option(_) => "modeled contract",
                    Instrument::Units(_) => "modeled unit",
                },
                &active,
                leg.contract.underlying(),
            ));
        }
        let state_dir = self.state_dir();
        let account = self
            .active_model_account()
            .filter(|account| account.id == job.account_id)
            .ok_or_else(|| {
                crate::accounts::read_only(
                    "Commit is for model accounts: the active account is not one, so nothing \
                     can be written to it",
                )
            })?;
        let path = crate::accounts::file_path(&state_dir, &account.id);
        let bytes = read_account_file(&state_dir, &path)?;
        let text = String::from_utf8(bytes.clone()).map_err(|_| {
            ApiError::new(
                crate::error::ErrorKind::Unprocessable,
                "invalid-trade-source",
                format!("{} is not valid UTF-8 text", path.display()),
            )
        })?;
        let tz = self
            .config
            .trades
            .timezone()
            .map_err(|err| ApiError::internal(err.to_string()))?;
        // Under `source_change`, which `set_time` also takes: the travel
        // state cannot move between here and the write.
        let travelling = self.travel.pinned();
        let today = self.today();
        let instant = self.now().with_timezone(&tz).naive_local();
        let fees = wingspan_core::commit::CommitFees {
            per_contract: account.fee_per_contract,
            per_contract_xsp: account.fee_per_contract_xsp,
            per_contract_other: account.fee_per_contract_other,
            per_share: account.fee_per_share,
        };
        let planned = |legs: Vec<wingspan_core::commit::CommitLeg>| {
            wingspan_core::commit::plan(&wingspan_core::commit::CommitInput {
                text: &text,
                legs,
                trade_ids: job.trade_ids.clone(),
                new_trade_name: job.new_trade_name.clone(),
                today,
                instant,
                fees,
                // Looking at the past, a commit must not land before rows
                // the file already holds: they would be written out of
                // order and change history the trader has already seen.
                refuse_later_activity: travelling.is_some(),
            })
            .map_err(|err| commit_problem(err, travelling))
        };
        let leg_at = |leg: &JobLeg, price: Decimal| wingspan_core::commit::CommitLeg {
            contract: leg.contract.clone(),
            qty: leg.qty,
            price,
        };
        let missing: Vec<Instrument> = job
            .legs
            .iter()
            .filter(|leg| leg.price.is_none())
            .map(|leg| leg.contract.clone())
            .collect();
        let mut marks: std::vec::IntoIter<(Decimal, crate::dto::CommitPriceSource)> =
            Vec::new().into_iter();
        if !missing.is_empty() {
            // Is the request sound at all (trades, name, quantities)? Asked
            // before the market is, so those refusals come first. The plan
            // itself is discarded.
            planned(
                job.legs
                    .iter()
                    .map(|leg| leg_at(leg, leg.price.unwrap_or(Decimal::ZERO)))
                    .collect(),
            )?;
            marks = price_missing(&missing)?.into_iter();
        }
        let priced: Vec<(
            wingspan_core::commit::CommitLeg,
            crate::dto::CommitPriceSource,
        )> = job
            .legs
            .iter()
            .map(|leg| {
                let (price, source) = match leg.price {
                    Some(price) => (price, crate::dto::CommitPriceSource::Given),
                    None => marks
                        .next()
                        .unwrap_or((Decimal::ZERO, crate::dto::CommitPriceSource::Mark)),
                };
                (leg_at(leg, price), source)
            })
            .collect();
        let plan = planned(priced.iter().map(|(leg, _)| leg.clone()).collect())?;
        if plan.text.len() > source::MAX_CSV_BYTES {
            return Err(ApiError::new(
                crate::error::ErrorKind::Unprocessable,
                "out-of-range",
                format!(
                    "the account file would grow past the {} byte limit for a Legs CSV",
                    source::MAX_CSV_BYTES
                ),
            ));
        }
        if job.dry_run {
            return Ok(CommitDone {
                account,
                plan,
                priced,
                today,
                committed: false,
            });
        }

        let backup = crate::accounts::backup_path(&state_dir, &account.id);
        wingspan_marketdata::atomic::write(&backup, &bytes).map_err(|err| {
            ApiError::internal(format!(
                "cannot write {}: {err}; nothing was committed",
                backup.display()
            ))
        })?;
        wingspan_marketdata::atomic::write(&path, plan.text.as_bytes()).map_err(|err| {
            ApiError::internal(format!(
                "cannot write {}: {err}; the account file is as it was",
                path.display()
            ))
        })?;
        self.reload(TradesChangedReason::Reload)
            .await
            .map_err(|err| {
                ApiError::internal(format!(
                    "the commit was written, but re-reading the book failed: {}",
                    err.detail()
                ))
            })?;
        self.request_refresh();
        Ok(CommitDone {
            account,
            plan,
            priced,
            today,
            committed: true,
        })
    }

    /// Re-read the active source.
    ///
    /// Returns the number of **open** trades, which is what
    /// `POST /api/v1/reload` reports and what the SPA shows.
    ///
    /// Serialised against every other load through [`AppState::reload_lock`],
    /// which the poll task and `POST /api/v1/reload` can start at any moment
    /// — including in the middle of a source change. A failed reload keeps
    /// the previous book on screen: see [`AppState::publish_failed`].
    pub async fn reload(&self, reason: TradesChangedReason) -> Result<usize, SourceError> {
        let _guard = self.reload_lock.lock().await;
        let saved = self.saved.load_full();
        let resolved = resolve_source(&self.config, &self.options, saved.as_deref());
        self.load_and_publish(&resolved, false, reason).await
    }

    /// The shared body of every load-then-publish: [`read_source`], then
    /// either [`AppState::publish`] on success or [`AppState::publish_failed`]
    /// on failure. The caller is expected to already hold
    /// [`AppState::reload_lock`] — this does not take it itself, because
    /// [`AppState::set_source`] needs to hold [`AppState::source_change`]
    /// across the same call.
    async fn load_and_publish(
        &self,
        resolved: &Resolved,
        prefer_cache: bool,
        reason: TradesChangedReason,
    ) -> Result<usize, SourceError> {
        match read_source(
            &self.config,
            &self.options,
            &self.state_dir(),
            resolved,
            prefer_cache,
            self.travel.pinned(),
        )
        .await
        {
            Ok(loaded) => {
                let book = self.book_state(loaded.book, loaded.retained.as_deref());
                self.backfill_loaded(&book).await;
                self.fetch_due.store(loaded.fetch_due, Ordering::Relaxed);
                Ok(self.publish(
                    loaded.active,
                    book,
                    loaded.digest,
                    loaded.note,
                    loaded.retained,
                    Some(reason),
                ))
            }
            Err(err) => {
                self.publish_failed(&err);
                Err(err)
            }
        }
    }

    /// `book`, whose text is `retained`, seen through the active underlying.
    /// The caller holds [`AppState::reload_lock`], so that cannot move before
    /// the publish.
    fn book_state(&self, book: Book, retained: Option<&Retained>) -> Arc<BookState> {
        Arc::new(BookState::from_book(
            book,
            &self.underlying(),
            Arc::new(trade_groups(&self.options, retained)),
        ))
    }

    /// Publish a freshly loaded book ([`AppState::book_state`]): re-points the
    /// market's quote universe at its contracts, stores one [`Published`],
    /// re-solves the statement rung against it, remembers the digest and the
    /// source note, and — when `reason` is given — tells SSE about it.
    ///
    /// `reason: None` is [`AppState::refetch`]'s "nothing changed" case: the
    /// [`ActiveSource`] is refreshed (a new `fetched_at`) but the book itself,
    /// and therefore the event, is not.
    ///
    /// While travelling the book is already the as-of book ([`read_source`]
    /// assembles it so), and a refresh is requested: the history chain does
    /// not fetch on a timer (the past cannot change), so without one a new
    /// universe — a commit's legs, another account's book — would stay
    /// unquoted at the selected instant.
    fn publish(
        &self,
        active: ActiveSource,
        book_state: Arc<BookState>,
        digest: Option<String>,
        note: Option<String>,
        retained: Option<Arc<Retained>>,
        reason: Option<TradesChangedReason>,
    ) -> usize {
        self.market.set_universe(book_state.contracts.clone());
        let count = book_state.book.open_trades().count();
        self.publish_source(active, book_state, digest, note, retained);
        if let Some(reason) = reason {
            // A closed channel just means nobody is on SSE right now.
            let _ = self.events.send(ServerEvent::TradesChanged { reason });
        }
        if self.travel.pinned().is_some() {
            self.request_refresh();
        }
        count
    }

    /// The part of [`AppState::publish`] that does not depend on the book
    /// changing at all — [`AppState::refetch`]'s "same digest" case reuses
    /// this directly, with the previous call's own `book` Arc, to refresh
    /// `fetched_at`/`stale`/`detail` without re-solving anything downstream.
    fn publish_source(
        &self,
        active: ActiveSource,
        book: Arc<BookState>,
        digest: Option<String>,
        note: Option<String>,
        retained: Option<Arc<Retained>>,
    ) {
        self.published.store(Arc::new(Published {
            source: Arc::new(active),
            book,
        }));
        // Left alone while travelling: the rung is not on the history
        // ladder, and it is re-solved when the app goes back to Live.
        if self.travel.pinned().is_none() {
            self.refresh_statement_source();
        }
        *self
            .last_digest
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = digest;
        *self.retained.lock().unwrap_or_else(PoisonError::into_inner) = retained;
        self.source_note.store(note.map(Arc::new));
    }

    /// A load that failed: keep the book exactly as it was, but say so on the
    /// [`ActiveSource`] the trader is looking at. No event, because nothing
    /// about the book actually changed — "a failed fetch keeps the previous
    /// book on screen" (`docs/IPC.md`).
    fn publish_failed(&self, err: &SourceError) {
        let current = self.published.load_full();
        let mut active = (*current.source).clone();
        active.detail = Some(err.detail().to_string());
        self.published.store(Arc::new(Published {
            source: Arc::new(active),
            book: Arc::clone(&current.book),
        }));
    }

    /// Ask the market service for a snapshot now rather than at its own next
    /// tick.
    ///
    /// `publish` only calls `set_universe`; nothing fetches, and the
    /// refresh loop sleeps 300 s while the market is closed. Without this a
    /// source change would leave the dashboard showing the *previous*
    /// source's snapshot for up to five minutes — every new contract
    /// `missing_quote`, an empty T+0 line, and an age chip that looks honest.
    ///
    /// It nudges the existing loop rather than spawning a refresh of its own,
    /// so two changes in quick succession cannot put two fetches on the wire
    /// at once, and so the answer is serialised behind whatever the loop is
    /// already doing. Synchronous, and safe outside a runtime: a CLI command
    /// builds an `AppState` with no refresh loop at all, and the nudge is then
    /// simply never collected. The desktop shell calls this when the window
    /// regains focus (`web/src-tauri/src/main.rs`), debounced there for the
    /// Schwab budget's sake.
    pub fn request_refresh(&self) {
        self.market.request_refresh();
    }

    // ---------------------------------------------------------- the Model tab

    /// Register the Model tab's contracts as the market's extra quote
    /// universe — the refresh loop quotes the book ∪ these — then run one
    /// refresh **and wait for it**, bounded by
    /// [`MarketService::refresh_deadline`], so the very next `risk_graph`
    /// prices every modeled leg off its own quote rather than a neighbour's
    /// vol.
    ///
    /// `contracts` is the complete set (an empty one clears the extras).
    /// They live on this [`MarketService`] only, so they die with the
    /// runtime: a source change, a settings save or a demo toggle builds a
    /// fresh one, and the SPA registers again on `app_ready` /
    /// `trades_changed`.
    ///
    /// A refresh never fails it. One that errors or overruns leaves the extras
    /// registered — the next scheduled refresh quotes them — and says so in
    /// [`ModelContractsOutcome::detail`]; `quoted`/`missing` are read off
    /// whatever snapshot is current afterwards.
    ///
    /// A contract that is not on the active underlying — a switch landed
    /// between the caller's check and this lock — is a `bad-request`, and
    /// nothing is registered: the extras belong to one symbol.
    pub async fn set_model_contracts(
        &self,
        mut contracts: Vec<OptionContract>,
    ) -> Result<ModelContractsOutcome, ApiError> {
        let _guard = self.model_contracts.lock().await;
        let active = self.underlying();
        if let Some(stray) = contracts.iter().find(|c| group_of(&c.underlying) != active) {
            return Err(crate::service::wrong_underlying(
                "modeled contract",
                &active,
                &stray.underlying,
            ));
        }
        contracts.sort();
        contracts.dedup();
        self.market.set_extra_universe(contracts.clone());
        self.model_raw.store(Arc::new(contracts.clone()));

        let deadline = self.market.refresh_deadline();
        let detail = match tokio::time::timeout(deadline, self.market.refresh_once()).await {
            Ok(Ok(_)) => None,
            Ok(Err(err)) => Some(format!(
                "the market refresh failed ({err}); the modeled contracts stay registered \
                 and the next scheduled refresh will quote them"
            )),
            Err(_) => Some(format!(
                "the market refresh did not finish within {} s; the modeled contracts stay \
                 registered and the next scheduled refresh will quote them",
                deadline.as_secs()
            )),
        };

        // "Quoted" means priceable off its own quote: a quote with no mark
        // solves no IV, so the leg would be priced off a neighbour exactly as
        // if it had not been quoted at all.
        let priced = self.priced().ok();
        let quoted = |contract: &OptionContract| {
            priced
                .as_ref()
                .and_then(|priced| priced.quote_for(contract).map(|q| q.mark.is_some()))
                .unwrap_or(false)
        };
        let missing: Vec<String> = contracts
            .iter()
            .filter(|c| !quoted(c))
            .map(OptionContract::to_tos_code)
            .collect();
        tracing::info!(
            contracts = contracts.len(),
            missing = missing.len(),
            refreshed = detail.is_none(),
            "set_model_contracts: registered the modeled contracts"
        );
        Ok(ModelContractsOutcome {
            contracts: contracts.len(),
            quoted: contracts.len() - missing.len(),
            missing,
            refreshed: detail.is_none(),
            detail,
        })
    }

    /// The contracts the last [`AppState::set_model_contracts`] registered,
    /// exactly as the model named them (an XSP leg as XSP, not its proxy).
    #[must_use]
    pub fn model_contracts(&self) -> Arc<Vec<OptionContract>> {
        self.model_raw.load_full()
    }

    /// The listed expirations of `product` — the active underlying or a
    /// product of it (XSP) — through the market service's in-memory cache.
    /// Needs no snapshot: a list of dates prices nothing.
    ///
    /// XSP's own listing when a provider has one, else SPX's PM expirations
    /// as XSP's ([`AppState::fallback_listing`]).
    pub async fn chain_expirations(&self, product: &str) -> Result<ChainListing, ApiError> {
        match self.market.expirations_of(product).await {
            Ok(listing) => Ok(listing),
            Err(err) => match index_proxy(product) {
                Some((base, ratio)) => {
                    self.fallback_listing(product, base, ratio, &reasons_of(&err))
                        .await
                }
                None => Err(chain_problem(&err)),
            },
        }
    }

    /// The listing of `product` when nothing lists it: `base`'s entries on its
    /// PM root, each under `product`'s own root — a third-Friday one as the
    /// `monthly` it is on a product with a single root — and the sentence that
    /// says so.
    async fn fallback_listing(
        &self,
        product: &str,
        base: &str,
        ratio: u32,
        reason: &str,
    ) -> Result<ChainListing, ApiError> {
        let mut listing = self
            .market
            .expirations_of(base)
            .await
            .map_err(|err| chain_problem(&err))?;
        let (from, to) = (weekly_root(base), weekly_root(product));
        listing.expirations.retain(|e| e.root == from);
        for expiry in &mut listing.expirations {
            expiry.root.clone_from(&to);
            if is_monthly_expiry(expiry.expiry) {
                expiry.kind = ExpiryKind::Monthly;
            }
        }
        listing
            .degraded
            .push(fallback_sentence(product, &from, ratio, reason));
        Ok(listing)
    }

    /// One listed expiration's chain on `product` (the active underlying or a
    /// product of it), with our own IVs and greeks.
    ///
    /// The order of the checks is the order of the errors `docs/IPC.md`
    /// promises: no snapshot (nothing to solve against) is `no-market-data`
    /// before any provider is asked anything; a ladder that cannot list
    /// chains is `chain-unavailable`; a pair it does not list is `not-found`.
    ///
    /// The chain is solved against the **book's** priced market — its spot,
    /// its calibrated forwards, its pricing parameters — so a contract's IV
    /// and greeks here are the numbers the positions table would show for it.
    /// A non-SPX chain adds a forward of its own only for an expiry the book
    /// has none for ([`wingspan_pricing::forward::chain_curve`]).
    ///
    /// XSP is quoted as itself. Only when no provider lists or quotes it is
    /// the answer SPX's PM chain seen as XSP ([`OptionChain::as_product`]),
    /// marked [`OptionChain::priced_from`] with the reason in `degraded`.
    pub async fn option_chain(
        &self,
        product: &str,
        expiry: NaiveDate,
        root: &str,
        scope: ChainScope,
    ) -> Result<OptionChain, ApiError> {
        let priced = self.view().1?;
        let Some((base, ratio)) = index_proxy(product) else {
            let quotes = self.listed_chain(product, expiry, root, scope).await?;
            return Ok(self.analysed(priced, product, quotes));
        };
        let reason = match self.own_chain(product, expiry, root, scope).await? {
            Ok(quotes) => return Ok(self.analysed(priced, product, quotes)),
            Err(reason) => reason,
        };
        let proxy_root = weekly_root(base);
        let quotes = self.listed_chain(base, expiry, &proxy_root, scope).await?;
        let mut chain = self.analysed(priced, base, quotes).as_product(product);
        chain
            .quotes
            .degraded
            .push(fallback_sentence(product, &proxy_root, ratio, &reason));
        chain.priced_from = Some(PROXY_ROOT);
        Ok(chain)
    }

    /// `product`'s quotes for a listed `(expiry, root)`.
    async fn listed_chain(
        &self,
        product: &str,
        expiry: NaiveDate,
        root: &str,
        scope: ChainScope,
    ) -> Result<ChainQuotes, ApiError> {
        let listing = self
            .market
            .expirations_of(product)
            .await
            .map_err(|err| chain_problem(&err))?;
        let listed = listing
            .find(expiry, root)
            .ok_or_else(|| not_listed(product, expiry, root))?;
        self.market
            .chain_of(product, listed, scope)
            .await
            .map_err(|err| chain_problem(&err))
    }

    /// A proxied product's **own** chain, or (the inner `Err`) why there is
    /// none to show: nothing lists it, nothing quotes it, or not one of its
    /// quotes has a price. The outer `Err` is a listing that answered and does
    /// not have this expiration — a 404, not a reason to show another
    /// product's.
    async fn own_chain(
        &self,
        product: &str,
        expiry: NaiveDate,
        root: &str,
        scope: ChainScope,
    ) -> Result<Result<ChainQuotes, String>, ApiError> {
        let listing = match self.market.expirations_of(product).await {
            Ok(listing) => listing,
            Err(err) => return Ok(Err(reasons_of(&err))),
        };
        let listed = listing
            .find(expiry, root)
            .ok_or_else(|| not_listed(product, expiry, root))?;
        Ok(match self.market.chain_of(product, listed, scope).await {
            Ok(quotes) if quotes.quotes.iter().any(|q| q.mark.is_some()) => Ok(quotes),
            Ok(quotes) => Err(format!("{}: no {product} quotes", quotes.source)),
            Err(err) => Err(reasons_of(&err)),
        })
    }

    /// `quotes`, all on `product`, solved and priced on `priced`'s market.
    fn analysed(
        &self,
        priced: Arc<PricedMarket>,
        product: &str,
        quotes: ChainQuotes,
    ) -> OptionChain {
        let market = &priced.market;
        // The chain's own source decides, not the snapshot's: a chain served
        // by a fallback rung is computed even when the book's quotes are
        // Theta Data's.
        let provider_greeks =
            provider_greeks_for(self.greeks_mode(), &quotes.source, &quotes.quotes);
        let ratio = index_proxy(product).map(|(_, ratio)| f64::from(ratio));
        let spot = market.spot / ratio.unwrap_or(1.0);
        let own_curve = |book: &ForwardCurve| {
            wingspan_pricing::forward::chain_curve(
                market.as_of,
                product,
                spot,
                &quotes.quotes,
                book,
                &market.params,
            )
        };
        let forwards = match ratio {
            None if product == DEFAULT_UNDERLYING => market.forwards.clone(),
            None => own_curve(&market.forwards),
            Some(ratio) => match market.products.get(product) {
                Some(own) => own_curve(&own.forwards),
                None => own_curve(
                    &ForwardCurve::flat(&market.params).or_carry_from(&market.forwards, ratio),
                ),
            },
        };
        let (mut analytics, warnings) = wingspan_pricing::chain_analytics_with(
            market.as_of,
            spot,
            &forwards,
            &market.params,
            &quotes.quotes,
            provider_greeks.as_ref(),
        );
        // The engine's greeks are per index point; a chain reads in the
        // points of the option it lists, as `as_product` leaves them.
        if let Some(ratio) = ratio {
            for row in &mut analytics {
                row.greeks = row.greeks.map(|g| Greeks {
                    delta: g.delta * ratio,
                    gamma: g.gamma * ratio * ratio,
                    ..g
                });
            }
        }
        let listed = quotes.expiry.clone();
        // The forward for the expiry as a whole: any contract on it has the
        // same settlement instant, so a call struck at the money stands in
        // for "this expiry" — the same `t` and the same curve the chain's own
        // IVs were solved with, even when the chain came back empty.
        let probe = OptionContract {
            underlying: product.to_string(),
            root: listed.root.clone(),
            expiry: listed.expiry,
            settlement: listed.settlement,
            strike: Decimal::from_f64(spot).unwrap_or(Decimal::ONE),
            right: wingspan_core::contract::Right::Call,
            multiplier: 100,
        };
        let t = priced.valuation().t_at(&probe, market.as_of);
        let forward = forwards.forward(listed.expiry, spot, t);
        // What the product itself prints, when somebody said: the solve
        // stays on the index ÷ the ratio, the one axis the graph has.
        let shown = priced
            .snapshot
            .product_spots
            .iter()
            .find(|level| level.symbol == product)
            .and_then(|level| level.last.to_f64())
            .filter(|level| level.is_finite() && *level > 0.0);

        OptionChain {
            dte: listed.dte(self.market.market_date()),
            expiry: listed,
            forward,
            spot: shown.unwrap_or(spot),
            analytics,
            warnings,
            quotes,
            priced,
            proxied_codes: BTreeMap::new(),
            priced_from: None,
        }
    }

    /// Probe a request without persisting or publishing anything — the whole
    /// of `probe_trade_source`. See [`source::probe`].
    pub async fn probe_source(&self, request: &SourceRequest) -> Result<ProbeReport, SourceError> {
        // A probe describes the source itself, so it reads it live: its
        // counts are what importing it would show at the present.
        let load_opts = load_options(&self.config, &self.options, None)
            .map_err(|e| SourceError::Internal(e.to_string()))?;
        source::probe(request, &self.config.trades, &load_opts).await
    }

    /// Import `request` as the trade source: resolve and build it (so a bad
    /// request 422s before anything is written), persist it *before* applying
    /// it (a choice the app would forget on the next boot is worse than a
    /// refused one), then load and publish like a restart.
    ///
    /// On a load failure the previous record is restored and [`Published`] is
    /// left completely untouched — the trader keeps seeing whatever they had
    /// before, plus the error. On success the price cache is forgotten (the
    /// old book's contracts must not haunt the new one) and a refresh is
    /// requested at once.
    pub async fn set_source(self: &Arc<Self>, request: SourceRequest) -> Result<(), SourceError> {
        let _guard = self.source_change.lock().await;
        let reference = request.resolve(&self.config.trades.tab)?;
        let source = source::build(&reference, &self.config.trades)?;

        let state_dir = self.state_dir();
        // Read before writing, so a load that fails can put the file back
        // exactly as it was — recent list and all.
        let restore = saved_source::read_record(&state_dir).ok().flatten();
        let mut recent = saved_source::recent(&state_dir);
        if let Some(previous) = self.saved.load_full() {
            // The source about to be replaced is worth one click later. Its
            // label and tab come from the *active* source (what the trader
            // was actually looking at), not re-derived from the saved
            // request, so a sheet whose tab changed since it was chosen is
            // remembered under the name it was showing.
            let current = self.source();
            let label = current.label().unwrap_or_default();
            let tab = current.tab();
            saved_source::push_recent_in(
                &state_dir,
                &mut recent,
                saved_source::entry_for(&previous.request, label, tab),
            );
        }

        // A persisted fact about the present, never the travelled-to instant.
        let now = self.wall_now();
        let record = saved_source::Record::chosen(request.clone(), now, recent);
        saved_source::write(&state_dir, &record).map_err(|err| {
            SourceError::Internal(format!(
                "cannot write {}: {err}",
                saved_source::path(&state_dir).display()
            ))
        })?;
        let previous_saved = self.saved.swap(Some(Arc::new(SavedSource {
            request: request.clone(),
            chosen_at: Some(now),
        })));

        let kind = match &reference {
            SourceRef::Sheet { .. } => SourceKind::Sheet,
            SourceRef::Csv { .. } => SourceKind::Csv,
            // `source::build` already refuses `Manual` above.
            SourceRef::Manual => unreachable!("build() refuses a manual source"),
        };
        let resolved = Resolved {
            source: Some(source),
            kind,
            chosen_at: Some(now),
            note: None,
        };

        let outcome = {
            let _guard = self.reload_lock.lock().await;
            self.load_and_publish(&resolved, false, TradesChangedReason::Reload)
                .await
        };
        match outcome {
            Ok(_) => {
                // The cached snapshot's quote universe is the previous book's
                // own contracts; the generation bump is what stops an
                // in-flight refresh restoring it.
                self.cache.forget();
                self.request_refresh();
                Ok(())
            }
            Err(err) => {
                let restored = match &restore {
                    Some(record) => saved_source::write(&state_dir, record),
                    None => saved_source::remove(&state_dir),
                };
                if let Err(restore_err) = restored {
                    tracing::warn!("could not restore the previous trade source: {restore_err}");
                }
                self.saved.store(previous_saved);
                Err(err)
            }
        }
    }

    /// Clear: stop showing these trades.
    ///
    /// **No file, directory or byte inside the user's own sheet, CSV or
    /// folder is read, moved, renamed or removed.** This command touches only
    /// Wingspan's own state directory: the pointer at the chosen source is
    /// forgotten (going to the front of the recent list, so re-importing it
    /// is one click), the fetched-bytes cache is deleted, the cached market
    /// snapshot is dropped, and the book falls back to `[trades]`'s
    /// configured default, to `--demo`'s book, or to nothing at all.
    ///
    /// Idempotent — clearing with nothing loaded is a success that changes
    /// nothing, never a 404.
    pub async fn clear_source(self: &Arc<Self>) -> Result<(), SourceError> {
        let _source_change_guard = self.source_change.lock().await;
        let _reload_guard = self.reload_lock.lock().await;
        self.clear_locked().await
    }

    /// The body of [`AppState::clear_source`], for a caller already holding
    /// [`AppState::source_change`] and [`AppState::reload_lock`] — Clear
    /// itself, and [`AppState::delete_account`] when the account deleted is
    /// the active one.
    async fn clear_locked(self: &Arc<Self>) -> Result<(), SourceError> {
        let state_dir = self.state_dir();

        let forgotten = self.saved.swap(None);
        if let Some(previous) = forgotten {
            let current = self.source();
            let label = current.label().unwrap_or_default();
            let tab = current.tab();
            let mut recent = saved_source::recent(&state_dir);
            saved_source::push_recent_in(
                &state_dir,
                &mut recent,
                saved_source::entry_for(&previous.request, label, tab),
            );
            saved_source::write(&state_dir, &saved_source::Record::forgotten(recent)).map_err(
                |err| {
                    SourceError::Internal(format!(
                        "cannot write {}: {err}",
                        saved_source::path(&state_dir).display()
                    ))
                },
            )?;
        }

        // The Legs cache is docs/CONFIG.md-frozen to go with a Clear, exactly
        // like `trade_source.json` itself: the trader asked to stop showing
        // these trades, and a stale cache would otherwise resurrect them the
        // next time nothing else could be read.
        if let Err(err) = source::cache::remove(&state_dir) {
            tracing::warn!("could not remove the trade-source cache: {err}");
        }
        self.cache.forget();

        let resolved = resolve_source(&self.config, &self.options, None);
        let at = self.travel.pinned();
        match read_source(
            &self.config,
            &self.options,
            &state_dir,
            &resolved,
            false,
            at,
        )
        .await
        {
            Ok(loaded) => {
                let book = self.book_state(loaded.book, loaded.retained.as_deref());
                self.backfill_loaded(&book).await;
                self.fetch_due.store(loaded.fetch_due, Ordering::Relaxed);
                self.publish(
                    loaded.active,
                    book,
                    loaded.digest,
                    loaded.note,
                    loaded.retained,
                    Some(TradesChangedReason::Reload),
                );
            }
            Err(err) => {
                // Nothing to fall back to is not a reason to fail the
                // request — the trades are already off the screen, and the
                // honest state is an empty book, not the one just cleared.
                let load_opts = load_options(&self.config, &self.options, at).unwrap_or_default();
                let active = ActiveSource {
                    source: resolved.source.clone(),
                    kind: resolved.kind,
                    chosen_at: resolved.chosen_at,
                    fetched_at: None,
                    stale: false,
                    detail: Some(err.detail().to_string()),
                    legs: 0,
                    rows_skipped: 0,
                };
                self.fetch_due.store(false, Ordering::Relaxed);
                self.publish(
                    active,
                    self.book_state(book::empty(&load_opts), None),
                    None,
                    None,
                    None,
                    Some(TradesChangedReason::Reload),
                );
            }
        }

        // The caller's guards are still held here — releasing them before
        // `request_refresh` buys nothing, since it never reaches back for
        // `reload_lock` or `source_change`.
        self.request_refresh();
        Ok(())
    }

    /// Delete the model account `id`: its registry entry, then its CSV and
    /// `.bak` — `delete_account`. The caller has already refused every id
    /// that is not a registered model account (`service::delete_account`);
    /// this re-checks the registry under the lock.
    ///
    /// Holds [`AppState::source_change`] and [`AppState::reload_lock`] for
    /// the whole call, so no commit, switch or reload can land between the
    /// steps. The order is chosen so a crash at any point leaves a state boot
    /// reads without trouble:
    ///
    /// 1. the registry entry goes first (atomically) — from then on nothing
    ///    lists the account, and a file left behind is at worst an orphan
    ///    nobody points at as a model account;
    /// 2. when it was the **active** account the app does exactly what Clear
    ///    does — pointer forgotten, cache dropped, the book falls back to
    ///    `[trades]` / the demo book / nothing, `trades_changed` — and never
    ///    jumps to another account on its own; otherwise only
    ///    `trade_source.json` is pruned of any mention of the file;
    /// 3. the two files are removed, one `remove_file` each on paths built
    ///    from the registry's validated slug; a missing one is no error.
    pub async fn delete_account(
        self: &Arc<Self>,
        id: &str,
    ) -> Result<crate::accounts::ModelAccount, ApiError> {
        let _source_change_guard = self.source_change.lock().await;
        let _reload_guard = self.reload_lock.lock().await;
        let state_dir = self.state_dir();
        let was_active = self
            .active_model_account()
            .is_some_and(|account| account.id == id);

        let account = crate::accounts::unregister(&state_dir, id)?;
        let file = crate::accounts::file_path(&state_dir, &account.id);

        if was_active {
            self.clear_locked().await.map_err(|err| {
                ApiError::internal(format!(
                    "the account was removed from the list, but the book could not be cleared: {}",
                    err.detail()
                ))
            })?;
        } else {
            self.forget_file(&state_dir, &file)?;
        }

        crate::accounts::remove_files(&state_dir, &account).map_err(|err| {
            ApiError::internal(format!(
                "the account was removed from the list, but its file could not be deleted: {err}"
            ))
        })?;
        tracing::info!(account = %account.id, was_active, "delete_account: deleted");
        Ok(account)
    }

    /// Drop every mention of `file` from `trade_source.json` — a `recent`
    /// entry, or the pointer itself when it names the file without it being
    /// the active book (the demo book is showing) — and from the in-memory
    /// pointer, so nothing later tries to load a file that is gone. A record
    /// that does not mention it is not rewritten.
    fn forget_file(&self, state_dir: &Path, file: &Path) -> Result<(), ApiError> {
        let names = |path: &Path| crate::accounts::same_account_file(state_dir, path, file);
        let names_request =
            |request: &SourceRequest| matches!(request, SourceRequest::Csv { path } if names(path));
        if self
            .saved
            .load()
            .as_deref()
            .is_some_and(|saved| names_request(&saved.request))
        {
            self.saved.store(None);
        }
        let Ok(Some(mut record)) = saved_source::read_record(state_dir) else {
            return Ok(());
        };
        let before = record.recent.len();
        record
            .recent
            .retain(|entry| !entry.path.as_deref().is_some_and(names));
        let mut changed = record.recent.len() != before;
        if record.source.as_ref().is_some_and(names_request) {
            record.source = None;
            record.chosen_at = None;
            changed = true;
        }
        if !changed {
            return Ok(());
        }
        saved_source::write(state_dir, &record).map_err(|err| {
            ApiError::internal(format!(
                "the account was removed from the list, but {} could not be rewritten: {err}",
                saved_source::path(state_dir).display()
            ))
        })
    }

    /// Fetch the active source again, without changing which one is active.
    ///
    /// `Ok(true)` means the bytes actually differ from what was published
    /// last (by digest, not by re-diffing the assembled book) and
    /// `trades_changed { reason: "fetch" }` was sent; `Ok(false)` means the
    /// fetch succeeded but nothing changed, so only `fetched_at`/`stale` on
    /// the [`ActiveSource`] move and nothing is broadcast.
    pub async fn refetch(self: &Arc<Self>) -> Result<bool, SourceError> {
        let _guard = self.reload_lock.lock().await;
        self.fetch_due.store(false, Ordering::Relaxed);

        let current = self.published.load_full();
        let resolved = Resolved {
            source: current.source.source.clone(),
            kind: current.source.kind,
            chosen_at: current.source.chosen_at,
            note: None,
        };
        match read_source(
            &self.config,
            &self.options,
            &self.state_dir(),
            &resolved,
            false,
            self.travel.pinned(),
        )
        .await
        {
            Ok(loaded) => {
                let unchanged = loaded.digest.is_some()
                    && loaded.digest
                        == *self
                            .last_digest
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                if unchanged {
                    self.publish_source(
                        loaded.active,
                        Arc::clone(&current.book),
                        loaded.digest,
                        loaded.note,
                        loaded.retained,
                    );
                    Ok(false)
                } else {
                    let book = self.book_state(loaded.book, loaded.retained.as_deref());
                    self.backfill_loaded(&book).await;
                    self.publish(
                        loaded.active,
                        book,
                        loaded.digest,
                        loaded.note,
                        loaded.retained,
                        Some(TradesChangedReason::Fetch),
                    );
                    Ok(true)
                }
            }
            Err(err) => {
                self.publish_failed(&err);
                Err(err)
            }
        }
    }

    /// Spawn the background task that turns `[trades] poll_secs` (and a
    /// cache-first boot's promise to fetch soon) into real work.
    ///
    /// Holds only a weak reference, like [`AppState::spawn_close_recorder`]:
    /// the returned handle aborts the task when dropped, and the task must
    /// never be the reason the app stays alive.
    #[must_use]
    pub fn spawn_source_refresher(self: &Arc<Self>) -> SourceRefresher {
        let due = self.fetch_due.load(Ordering::Relaxed);
        let interval = self.config.trades.poll_interval();
        let weak = Arc::downgrade(self);
        SourceRefresher(tokio::spawn(async move {
            if due {
                if let Some(state) = weak.upgrade() {
                    if let Err(err) = state.refetch().await {
                        tracing::warn!("the post-boot trade-source refetch failed: {err}");
                    }
                } else {
                    return;
                }
            }
            let Some(interval) = interval else { return };
            loop {
                tokio::time::sleep(interval).await;
                let Some(state) = weak.upgrade() else { return };
                if let Err(err) = state.refetch().await {
                    tracing::warn!("scheduled trade-source refetch failed: {err}");
                }
            }
        }))
    }

    /// The closes we have on file, per underlying, keyed by session.
    #[must_use]
    pub fn closes(&self) -> &Arc<Closes> {
        &self.closes
    }

    /// The `statement` rung, so callers can ask what it was calibrated at.
    #[must_use]
    pub fn statement_source(&self) -> &Arc<ReloadableStatementIv> {
        &self.statement
    }

    /// Re-solve the `statement` provider from the newest statement and the
    /// index level **for that statement's own date**.
    pub fn refresh_statement_source(&self) {
        let book = self.book();
        let statement = book.book.latest_statement();
        let spot = self.statement_spot(statement);
        let reason = self
            .statement
            .refresh(statement, spot, &self.params, &self.clock);
        tracing::debug!("statement marks: {reason}");
    }

    /// Record a snapshot's index level under the session it came from, and
    /// re-solve the statement surface if that session is the statement's.
    ///
    /// This is the only thing that fills the close ledger, so it must run for
    /// every published snapshot — see [`AppState::spawn_close_recorder`].
    ///
    /// Nothing at all while travelling: a historical snapshot's level is an
    /// intraday print from the past (filing it would make it a session's
    /// "close"), and the statement rung is left alone until Live.
    pub fn observe_snapshot(&self, snapshot: &MarketSnapshot) {
        let _gate = self
            .travel_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.travel.pinned().is_some() || self.market.in_history() {
            return;
        }
        self.observe_live(snapshot);
    }

    /// [`AppState::observe_snapshot`]'s body, for a caller that already
    /// holds `travel_gate` and knows the snapshot is live.
    fn observe_live(&self, snapshot: &MarketSnapshot) {
        let Some(date) = self.closes.record(snapshot) else {
            return;
        };
        if snapshot.spot.symbol != DEFAULT_UNDERLYING {
            return;
        }
        let statement_date = self
            .published
            .load()
            .book
            .book
            .latest_statement()
            .map(|s| s.as_of);
        if statement_date == Some(date) {
            self.refresh_statement_source();
        }
    }

    /// The index level to calibrate the statement's IVs against.
    ///
    /// It must be the level **on the statement date**, not today's. The chain
    /// hands the live spot to `observe_spot` before asking for quotes, so
    /// calibrating at that same number makes sticky-strike repricing an
    /// identity: the statement's own marks come back, the index move
    /// disappears, and only theta survives. `docs/DOMAIN.md` says "with that
    /// day's spot" for exactly this reason.
    ///
    /// So: the recorded close for the statement's session, else a snapshot
    /// whose *spot print* belongs to that session, else nothing — and the
    /// statement rung reports why rather than guessing.
    fn statement_spot(&self, statement: Option<&Statement>) -> Option<f64> {
        let date = statement?.as_of;
        let closes = self.closes.for_underlying(DEFAULT_UNDERLYING);
        if let Some(close) = closes.get(date) {
            return Some(close);
        }
        self.market
            .current()
            .or_else(|| self.cache.snapshot())
            .filter(|s| s.spot.symbol == DEFAULT_UNDERLYING)
            .filter(|s| closes.snapshot_date(s) == Some(date))
            .and_then(|s| s.spot.last.to_f64())
            .filter(|s| s.is_finite() && *s > 0.0)
    }

    /// Watch the market service and file every published index level — and,
    /// on the same tick, re-read the book once the New York date has rolled
    /// past its valuation date ([`AppState::roll_valuation_date`]).
    ///
    /// Dropping the returned handle stops the task, and it holds only a weak
    /// reference so it can never keep the app alive on its own.
    #[must_use]
    pub fn spawn_close_recorder(self: &Arc<Self>) -> CloseRecorder {
        let mut snapshots = self.market.subscribe();
        let weak = Arc::downgrade(self);
        CloseRecorder(tokio::spawn(async move {
            while snapshots.changed().await.is_ok() {
                let Some(state) = weak.upgrade() else { return };
                let latest = snapshots.borrow_and_update().clone();
                if let Some(snapshot) = latest {
                    state.observe_published(&snapshot);
                }
                if let Err(err) = state.roll_valuation_date().await {
                    tracing::warn!("re-reading the trade source for the new day failed: {err}");
                }
            }
        }))
    }
}

impl AppState {
    /// The close recorder's guarded [`AppState::observe_snapshot`]: file
    /// `snapshot` only when, under `travel_gate`, the app is live **and**
    /// `snapshot` is still the market's current one.
    ///
    /// The second test is what makes the recorder safe at a switch. The
    /// watch channel can hand it a historical snapshot that the app has
    /// since left (Live republished the stashed live one after it was read);
    /// "live now" alone would then file a past intraday level as a close. In
    /// live mode the current snapshot is always a live one (history mode is
    /// only entered and left under the gate, and a fetch that straddles a
    /// switch publishes nothing), so a snapshot that is current *and* seen
    /// live is live. A superseded live snapshot is skipped harmlessly: its
    /// successor is observed in turn.
    fn observe_published(&self, snapshot: &Arc<MarketSnapshot>) {
        let _gate = self
            .travel_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.travel.pinned().is_some() || self.market.in_history() {
            return;
        }
        if !self
            .market
            .current()
            .is_some_and(|current| Arc::ptr_eq(&current, snapshot))
        {
            return;
        }
        self.observe_live(snapshot);
    }

    // ---------------------------------------------------------- time travel

    /// Make `target` "now" for the whole app, or (`None`) go back to Live.
    ///
    /// Serialised against every source change, commit and load by taking
    /// [`AppState::source_change`] then [`AppState::reload_lock`] for the
    /// whole call, so no book can be published from under it.
    ///
    /// **Travel to `T`** is fetch-then-commit:
    ///
    /// 1. refuse when no history source is registered (422
    ///    `history-unavailable`), when `T` is after the present (422
    ///    `out-of-range`) or before the history's first instant (422
    ///    `no-history`);
    /// 2. re-assemble the book as of `T` from the retained text (no network,
    ///    no trade source);
    /// 3. ask the history source for the settlement close of every expired
    ///    leg (and every leg expiring on `T`'s date) the ledger has no final
    ///    print for, usable at `T`;
    /// 4. resolve the market snapshot at `T` for that book's universe
    ///    ([`MarketService::preview`]). Any failure: 422 `no-history` with the
    ///    providers' own sentences, and **nothing** has changed;
    /// 5. then, with no `.await` in between: pin the clock, hold the
    ///    backfilled closes, switch the market service to its history ladder
    ///    with that snapshot, publish the as-of book and emit
    ///    `trades_changed { reload }`.
    ///
    /// The Model tab's registration lock is held from step 4's universe to
    /// the switch, so a modeled contract registered meanwhile is either in
    /// the preview or quoted afterwards through the history ladder — never
    /// lost to a fetch discarded at the switch.
    ///
    /// **Back to Live** never fails and never needs a network (it may first
    /// ask, briefly, for a missing settlement close —
    /// [`AppState::live_closes`]): unpin, leave
    /// history mode (the live snapshot from before the trip is shown at once
    /// and a live fetch requested), re-assemble the live book from the same
    /// text, emit. Already live: a no-op that succeeds.
    ///
    /// Nothing about this is persisted; a rebuild or a restart is live.
    pub async fn set_time(&self, target: Option<DateTime<Utc>>) -> Result<(), ApiError> {
        self.set_time_by(|_| Ok(target)).await
    }

    /// [`AppState::set_time`] with the target decided **under the locks**:
    /// `resolve` reads the state as it is once every earlier switch has
    /// finished, so a relative move (`step`) starts from where the previous
    /// one landed, never from where the app was when the request arrived.
    pub async fn set_time_by<F>(&self, resolve: F) -> Result<(), ApiError>
    where
        F: FnOnce(&Self) -> Result<Option<DateTime<Utc>>, ApiError>,
    {
        let _source_change = self.source_change.lock().await;
        let _reload = self.reload_lock.lock().await;
        match resolve(self)? {
            None => {
                self.go_live_locked().await;
                Ok(())
            }
            Some(at) => self.travel_locked(at).await,
        }
    }

    /// [`AppState::set_time`]`(None)`, under its locks.
    async fn go_live_locked(&self) {
        if self.travel.pinned().is_none() && !self.market.in_history() {
            return;
        }
        let retained = self.retained();
        let book = assemble(&self.config, &self.options, retained.as_deref(), None);
        let book_state = self.book_state(book, retained.as_deref());
        let closes = self.live_closes(&book_state, self.wall_now()).await;
        let _gate = self
            .travel_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.travel.pin(None);
        self.hold_closes(closes);
        // The live universe first: `leave_history` wakes the refresh loop,
        // and that first live fetch must quote the live book, not the
        // as-of one (a missing quote would otherwise stand until the next
        // scheduled tick — five minutes with the market closed).
        self.market.set_universe(book_state.contracts.clone());
        self.market.leave_history();
        self.publish_time_change(book_state);
        tracing::info!("time travel: back to live");
    }

    /// [`AppState::set_time`]`(Some(at))`, under its locks.
    async fn travel_locked(&self, at: DateTime<Utc>) -> Result<(), ApiError> {
        use crate::error::ErrorKind;
        let label = crate::travel::new_york_label(at);
        if self.history.is_empty() {
            return Err(crate::travel::history_unavailable());
        }
        let present = self.wall_now();
        if at > present {
            return Err(ApiError::new(
                ErrorKind::Unprocessable,
                "out-of-range",
                format!(
                    "{label} is in the future; the latest moment to look at is {}",
                    crate::travel::new_york_label(present)
                ),
            ));
        }
        if let Some(earliest) = self.registry.history_earliest() {
            if at < earliest {
                return Err(ApiError::new(
                    ErrorKind::Unprocessable,
                    "no-history",
                    format!(
                        "Option data is not available for {label}: {} starts on {}",
                        self.history_names().join(", "),
                        crate::travel::new_york_label(earliest)
                    ),
                ));
            }
        }
        let Some(chain) = self.registry.history_chain_at(at) else {
            return Err(crate::travel::history_unavailable());
        };
        let chain = Arc::new(chain);

        // The book as of `at`, from memory.
        let retained = self.retained();
        let book = assemble(&self.config, &self.options, retained.as_deref(), Some(at));
        let book_state = self.book_state(book, retained.as_deref());

        // Fetch everything before changing anything.
        let _models = self.model_contracts.lock().await;
        let closes = self.backfill_closes(&book_state, at, None).await;
        let snapshot = self
            .market
            .preview(&chain, book_state.contracts.clone())
            .await
            .map_err(|err| {
                ApiError::new(
                    ErrorKind::Unprocessable,
                    "no-history",
                    format!(
                        "Option data is not available for {label}: {}",
                        reasons_of(&err)
                    ),
                )
            })?;

        // Commit: no `.await` from here on.
        let _gate = self
            .travel_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.travel.pin(Some(at));
        self.hold_closes(closes);
        // The as-of universe goes in with the chain, under the service's
        // switch lock: a refresh beginning right after the switch must quote
        // the as-of book, not the one being left (`enter_history`).
        self.market
            .enter_history(chain, snapshot, book_state.contracts.clone());
        self.publish_time_change(book_state);
        tracing::info!(at = %at, "time travel: looking at {label}");
        Ok(())
    }

    /// The settlement closes the active group's trades in `book` need at `at`
    /// and the ledgers cannot give: one per underlying and expiry date of an
    /// expired leg (any trade, open or closed) and of a held leg that expires
    /// on `at`'s own date and has settled by then, with no final print usable
    /// at `at` (for a stock: whose official close is not held yet). An XSP leg
    /// asks for XSP's close and, separately, SPX's. The dates are asked for
    /// together, each of the history sources in turn; the first level wins.
    ///
    /// `within` caps the whole pass: what has not answered by then is
    /// skipped. Never fails: a date no source can answer is skipped too, and
    /// the leg settles on the ladder's next rung with the estimate sentence
    /// that rung carries (warnings are data). Nothing is stored here — the
    /// caller holds the answers ([`AppState::hold_closes`]) only once the
    /// whole switch has succeeded.
    async fn backfill_closes(
        &self,
        book: &BookState,
        at: DateTime<Utc>,
        within: Option<std::time::Duration>,
    ) -> Vec<BackfilledClose> {
        let deadline = within.map(|within| tokio::time::Instant::now() + within);
        let today = book::market_date(at);
        let mut wanted: std::collections::BTreeSet<(String, NaiveDate)> =
            std::collections::BTreeSet::new();
        for assembled in book.active_open().chain(book.active_closed()) {
            let expired = assembled.position.expired_legs.iter().map(|l| &l.contract);
            let held = assembled
                .position
                .legs
                .iter()
                .map(|l| &l.contract)
                .filter(|c| c.expiry == today);
            for contract in expired.chain(held) {
                let base = group_of(&contract.underlying);
                for underlying in [contract.underlying.as_str(), base] {
                    let ledger = self.closes.for_underlying(underlying);
                    if ledger.close_instant(contract.expiry) <= at
                        && ledger.needs_official(contract.expiry, Some(at))
                    {
                        wanted.insert((underlying.to_string(), contract.expiry));
                    }
                }
            }
        }
        let asked = wanted.into_iter().map(|(underlying, date)| async move {
            let answer = self.official_close(&underlying, date);
            let level = match deadline {
                None => answer.await,
                Some(deadline) => {
                    if let Ok(level) = tokio::time::timeout_at(deadline, answer).await {
                        level
                    } else {
                        tracing::info!("no time left to ask for the {underlying} close of {date}");
                        None
                    }
                }
            };
            level.map(|level| BackfilledClose {
                underlying,
                date,
                level,
            })
        });
        futures::future::join_all(asked)
            .await
            .into_iter()
            .flatten()
            .collect()
    }

    /// `underlying`'s close of `date` from the first history source that has
    /// it.
    async fn official_close(&self, underlying: &str, date: NaiveDate) -> Option<f64> {
        for source in &self.history {
            match source.close_on(underlying, date).await {
                Ok(Some(level)) if level.is_finite() && level > 0.0 => return Some(level),
                Ok(_) => {}
                Err(err) => {
                    tracing::info!(
                        "no {underlying} close for {date} from {}: {err}",
                        source.name()
                    );
                }
            }
        }
        None
    }

    /// The closes a **live** book needs, within [`LIVE_BACKFILL_CAP`].
    ///
    /// For every group, SPX included: the app records a close only for the
    /// group it is on, so an app left on AAPL over the bell filed none for
    /// SPX, and the other way round. A book whose expiry dates all have a
    /// final index print on file asks for nothing.
    async fn live_closes(&self, book: &BookState, now: DateTime<Utc>) -> Vec<BackfilledClose> {
        self.backfill_closes(book, now, Some(LIVE_BACKFILL_CAP))
            .await
    }

    /// Hold the settlement closes a freshly **loaded** book needs: while
    /// travelling for any group (an account switch, a commit's re-read, a
    /// refetch: its expired legs may not be the ones the switch backfilled),
    /// live within [`LIVE_BACKFILL_CAP`]. The caller holds
    /// [`AppState::reload_lock`] (or is the boot), so the instant cannot move
    /// under it; the closes are facts about the past, so holding them before
    /// the publish changes nothing a refusal would have to undo.
    async fn backfill_loaded(&self, book: &BookState) {
        let closes = match self.travel.pinned() {
            Some(at) => self.backfill_closes(book, at, None).await,
            None => self.live_closes(book, self.now()).await,
        };
        self.hold_closes(closes);
    }

    /// Put backfilled closes beside their ledgers, in memory only.
    fn hold_closes(&self, closes: Vec<BackfilledClose>) {
        for close in closes {
            self.closes
                .for_underlying(&close.underlying)
                .backfill(close.date, close.level);
        }
    }

    // ------------------------------------------------- the active underlying

    /// Make the group `symbol` belongs to the active one: its trades, its
    /// market, its chain. `xsp` is a product of SPX, so it activates SPX.
    ///
    /// Under the locks a move in time takes, in its order
    /// ([`AppState::source_change`], [`AppState::reload_lock`], the model
    /// registration lock, `travel_gate`), and **fetch-then-commit** like it:
    ///
    /// 1. normalize — a symbol that is not one, or is not supported, is a 400
    ///    `bad-request` with the reason; the active group is a no-op success;
    /// 2. the book, from memory, seen through the new group;
    /// 3. a market for it: live, the snapshot this session last had of the
    ///    group, else a preview through the live ladder, else (nobody
    ///    answering) the group's last snapshot on disk, labelled `cache` with
    ///    its age; while travelling, a
    ///    preview through the history ladder at the **same** instant. Failing
    ///    that is what a mistyped symbol looks like: 422
    ///    `underlying-unavailable` (live) or `no-history` (travelling), and
    ///    nothing at all has changed;
    /// 4. with no `.await` in between: the market service, the model's
    ///    contracts (cleared — they belong to a symbol), the book, the
    ///    remembered symbol and `trades_changed { underlying }`. A fetch for
    ///    the old group still on the wire is discarded by the service's epoch.
    ///
    /// Live, a refresh is then requested: a kept snapshot is as old as its
    /// `as_of` says.
    pub async fn set_underlying(&self, symbol: &str) -> Result<(), ApiError> {
        use crate::error::ErrorKind;
        let named =
            normalize_symbol(symbol).map_err(|err| ApiError::bad_request(err.to_string()))?;
        let group = group_of(&named).to_string();
        let _source_change = self.source_change.lock().await;
        let _reload = self.reload_lock.lock().await;
        if self.underlying() == group {
            return Ok(());
        }
        let book_state = Arc::new(self.book().through(&group));

        // Fetch everything before changing anything.
        let _models = self.model_contracts.lock().await;
        let contracts = book_state.contracts.clone();
        let travelling = self.travel.pinned();
        let (snapshot, history, closes) = if let Some(at) = travelling {
            let label = crate::travel::new_york_label(at);
            let chain = self
                .market
                .history_chain()
                .ok_or_else(crate::travel::history_unavailable)?;
            let snapshot = self
                .market
                .preview_underlying(&chain, &group, contracts.clone())
                .await
                .map_err(|err| {
                    ApiError::new(
                        ErrorKind::Unprocessable,
                        "no-history",
                        format!(
                            "Option data is not available for {group} at {label}: {}",
                            reasons_of(&err)
                        ),
                    )
                })?;
            let closes = self.backfill_closes(&book_state, at, None).await;
            (snapshot, Some(chain), closes)
        } else {
            let snapshot = if let Some(kept) = self.market.retained(&group) {
                (*kept).clone()
            } else {
                match self.preview_live(&group, contracts.clone()).await {
                    Ok(snapshot) => snapshot,
                    // Priced before, just not now: shown as old as it is,
                    // like a start with no provider. A mistyped symbol has
                    // no such file.
                    Err(refusal) => self.market.cached(&group).ok_or(refusal)?,
                }
            };
            let closes = self.live_closes(&book_state, self.now()).await;
            (snapshot, None, closes)
        };

        // Commit: no `.await` from here on.
        {
            let _gate = self
                .travel_gate
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            self.hold_closes(closes);
            // Before the market moves, so the event precedes the `snapshot`
            // the switch publishes; a reader it wakes waits on the gate
            // ([`AppState::view`]) and sees the finished switch.
            let _ = self.events.send(ServerEvent::TradesChanged {
                reason: TradesChangedReason::Underlying,
            });
            self.market.switch_underlying(UnderlyingSwitch {
                underlying: group.clone(),
                book: contracts,
                snapshot,
                history,
            });
            self.model_raw.store(Arc::new(Vec::new()));
            let current = self.published.load_full();
            self.published.store(Arc::new(Published {
                source: Arc::clone(&current.source),
                book: book_state,
            }));
        }
        self.remember_underlying(&group);
        if travelling.is_none() {
            self.request_refresh();
        }
        tracing::info!("set_underlying: now on {group}");
        Ok(())
    }

    /// `group`'s market through the live ladder, bounded like a refresh — or
    /// the refusal a mistyped symbol gets.
    async fn preview_live(
        &self,
        group: &str,
        contracts: Vec<OptionContract>,
    ) -> Result<MarketSnapshot, ApiError> {
        let refused = |reasons: String| {
            ApiError::new(
                crate::error::ErrorKind::Unprocessable,
                "underlying-unavailable",
                format!("No price for {group}: {reasons}"),
            )
        };
        let chain = self.market.live_chain();
        let deadline = self.market.refresh_deadline();
        let preview = self.market.preview_underlying(&chain, group, contracts);
        match tokio::time::timeout(deadline, preview).await {
            Ok(Ok(snapshot)) => Ok(snapshot),
            Ok(Err(err)) => Err(refused(reasons_of(&err))),
            Err(_) => Err(refused(format!(
                "no provider answered within {} s",
                deadline.as_secs()
            ))),
        }
    }

    /// Note a finished switch: in memory always, on disk only for a run that
    /// reads the file back. Failing to write it costs the next start the
    /// symbol, not this switch.
    fn remember_underlying(&self, group: &str) {
        let record = {
            let mut held = self
                .recent_underlyings
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *held = held.switched_to(group);
            held.clone()
        };
        if !remembers_underlying(&self.options) {
            return;
        }
        if let Err(err) = active_underlying::write(&self.state_dir(), &record) {
            tracing::warn!("could not remember the active underlying: {err}");
        }
    }

    /// Publish a book re-assembled for a time change: the same
    /// [`ActiveSource`], digest, note and retained text — only the instant
    /// moved — then `trades_changed { reload }`. The caller holds both locks
    /// and `travel_gate`.
    fn publish_time_change(&self, book: Arc<BookState>) {
        self.market.set_universe(book.contracts.clone());
        let current = self.published.load_full();
        self.published.store(Arc::new(Published {
            source: Arc::clone(&current.source),
            book,
        }));
        if self.travel.pinned().is_none() {
            self.refresh_statement_source();
        }
        let _ = self.events.send(ServerEvent::TradesChanged {
            reason: TradesChangedReason::Reload,
        });
    }

    /// The text behind the published book.
    fn retained(&self) -> Option<Arc<Retained>> {
        self.retained
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// The close-recording task; aborts when dropped.
#[derive(Debug)]
pub struct CloseRecorder(tokio::task::JoinHandle<()>);

impl Drop for CloseRecorder {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The background source-refresher task; aborts when dropped. See
/// [`AppState::spawn_source_refresher`].
#[derive(Debug)]
pub struct SourceRefresher(tokio::task::JoinHandle<()>);

impl Drop for SourceRefresher {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// What [`AppState::set_model_contracts`] achieved — the body of
/// `set_model_contracts`'s answer, before it is a DTO.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelContractsOutcome {
    /// Distinct contracts registered.
    pub contracts: usize,
    /// How many of them the current snapshot quotes with a mark.
    pub quoted: usize,
    /// TOS codes of the rest, in contract order.
    pub missing: Vec<String>,
    /// The refresh finished in time and succeeded.
    pub refreshed: bool,
    /// Why it did not, when it did not.
    pub detail: Option<String>,
}

/// One expiration's chain with our analytics — what `option_chain` answers,
/// before it is a DTO.
#[derive(Debug)]
pub struct OptionChain {
    /// The priced market the analytics were solved against (its spot is the
    /// response's spot).
    pub priced: Arc<PricedMarket>,
    /// The listed expiration, as the listing names it.
    pub expiry: ChainExpiry,
    /// Calendar days from the market date.
    pub dte: i64,
    /// The book's forward for this expiry (÷ the ratio in a [proxy
    /// view](OptionChain::as_product)).
    pub forward: f64,
    /// The chain underlying's spot: the snapshot's; for XSP its own level when
    /// a provider gave one, else the snapshot's ÷ the ratio.
    pub spot: f64,
    /// The provider's quotes: sorted by contract, one per contract.
    pub quotes: ChainQuotes,
    /// One per quote, same order.
    pub analytics: Vec<ContractAnalytics>,
    pub warnings: Vec<PricingWarning>,
    /// In a [proxy view](OptionChain::as_product): each re-keyed product
    /// code → the SPX proxy code its quote (and its warnings) came from, so
    /// [`OptionChain::warning_views`] can say `(via SPXW…)`. Empty otherwise.
    pub proxied_codes: BTreeMap<String, String>,
    /// `Some("SPXW")` for an XSP chain built from the proxy's, else `None`.
    pub priced_from: Option<&'static str>,
}

impl OptionChain {
    /// This (SPX) chain as the chain of `product`, a fixed fraction of it
    /// ([`index_proxy`]: XSP is SPX ÷ 10). A product with no proxy row is
    /// the chain unchanged.
    ///
    /// Pure arithmetic on the SPX answer — nothing is fetched or re-solved,
    /// so an XSP row is *exactly* its SPXW proxy row scaled:
    ///
    /// * spot (unless a provider gave the product's own level), forward, every
    ///   strike and every `bid`/`ask`/`last`/`mark` ÷
    ///   ratio (strikes and quoted prices in `Decimal`, so 6525 → 652.5
    ///   exactly);
    /// * every contract becomes the product's own (`XSP`, root `XSP`, PM),
    ///   and so does the listed expiration;
    /// * `iv` and `iv_hint` unchanged (homogeneity: the same vol prices
    ///   both);
    /// * greeks per contract **in the product's own points**, what a trader
    ///   reads on an XSP chain: delta unchanged, gamma × ratio, theta and
    ///   vega ÷ ratio (position and risk-graph greeks stay SPX-point
    ///   exposure, 0.1 × the proxy's — against these own-terms greeks that
    ///   is delta × 0.1, gamma × 0.01, theta and vega × 1);
    /// * `volume`, `open_interest` and `greeks_hint` dropped — they are the
    ///   SPX contract's, not this one's. Provider greeks are not lost with
    ///   the hint: [`AppState::option_chain`] applied them to the SPX
    ///   analytics before this view, so the own-terms scaling above applies
    ///   to them exactly as to model greeks, and each row's `greeks_source`
    ///   flags ride through unchanged;
    /// * warnings re-keyed to the product's codes, each remembered in
    ///   [`OptionChain::proxied_codes`] so its message can carry the
    ///   `(via SPXW…)` marker — the prices in a reason are the proxy's.
    #[must_use]
    pub fn as_product(mut self, product: &str) -> Self {
        let Some((_, ratio)) = index_proxy(product) else {
            return self;
        };
        let (dec_ratio, f_ratio) = (Decimal::from(ratio), f64::from(ratio));
        let root = weekly_root(product);
        let settlement = settlement_for_root(product, &root).unwrap_or(Settlement::Pm);
        let own = |c: &OptionContract| OptionContract {
            underlying: product.to_string(),
            root: root.clone(),
            expiry: c.expiry,
            settlement,
            strike: (c.strike / dec_ratio).normalize(),
            right: c.right,
            multiplier: c.multiplier,
        };
        let price = |p: Option<Decimal>| p.map(|p| (p / dec_ratio).normalize());

        let mut codes: BTreeMap<String, String> = BTreeMap::new();
        for quote in &mut self.quotes.quotes {
            let contract = own(&quote.contract);
            codes.insert(quote.contract.to_tos_code(), contract.to_tos_code());
            quote.contract = contract;
            quote.bid = price(quote.bid);
            quote.ask = price(quote.ask);
            quote.last = price(quote.last);
            quote.mark = price(quote.mark);
            quote.greeks_hint = None;
            quote.volume = None;
            quote.open_interest = None;
        }
        for analytics in &mut self.analytics {
            analytics.contract = own(&analytics.contract);
            analytics.mark = analytics.mark.map(|m| m / f_ratio);
            analytics.forward /= f_ratio;
            analytics.greeks = analytics.greeks.map(|g| Greeks {
                delta: g.delta,
                gamma: g.gamma * f_ratio,
                theta: g.theta / f_ratio,
                vega: g.vega / f_ratio,
            });
        }
        for warning in &mut self.warnings {
            // Every per-contract variant, `mark_from_last` included (this
            // list once missed it, leaving that warning keyed by the proxy).
            if let Some(contract) = warning.contract_mut() {
                if let Some(code) = codes.get(contract.as_str()) {
                    self.proxied_codes
                        .insert(code.clone(), std::mem::replace(contract, code.clone()));
                }
            }
        }
        self.quotes.expiry.root.clone_from(&root);
        self.quotes.expiry.settlement = settlement;
        self.expiry.root = root;
        self.expiry.settlement = settlement;
        self.forward /= f_ratio;
        self.spot = self
            .priced
            .snapshot
            .product_spots
            .iter()
            .find(|level| level.symbol == product)
            .and_then(|level| level.last.to_f64())
            .filter(|level| level.is_finite() && *level > 0.0)
            .unwrap_or(self.spot / f_ratio);
        self
    }

    /// The chain's warnings as the response lists them. A warning re-keyed
    /// by [`OptionChain::as_product`] reads like the trade path's —
    /// `XSP…P655: implied vol not solved (crossed market: bid 18.7 > ask
    /// 18.4) (via SPXW…P6550)` — because the prices in its reason are the
    /// proxy's, not the product's.
    #[must_use]
    pub fn warning_views(&self) -> Vec<wingspan_core::warning::WarningView> {
        self.warnings
            .iter()
            .map(|warning| {
                let own = warning.contract();
                let via = own.and_then(|own| self.proxied_codes.get(own).map(|proxy| (own, proxy)));
                match via {
                    Some((own, proxy)) => crate::dto::via_proxy(warning, own, proxy),
                    None => crate::dto::pricing_warning(warning),
                }
            })
            .collect()
    }

    /// Drop the rows of a [proxy view](OptionChain::as_product) whose strike
    /// is not a whole number, except those `keep` names.
    ///
    /// SPX's 5-point grid ÷ 10 is a 0.5-point grid, but XSP lists whole-dollar
    /// strikes only, so a 652.5 row would be a contract that does not exist
    /// and an order for it would be refused. `keep` pins a fractional strike
    /// the book holds or the model registered, so its Pos/Model still show.
    /// Quotes, analytics and warnings stay in lockstep. A whole-strike chain
    /// (any SPX one) is returned unchanged.
    #[must_use]
    pub fn whole_strikes_only(mut self, keep: impl Fn(&OptionContract) -> bool) -> Self {
        let listed = |c: &OptionContract| c.strike.fract().is_zero() || keep(c);
        let mut dropped: Vec<String> = Vec::new();
        let mut kept_analytics = Vec::with_capacity(self.analytics.len());
        let mut kept_quotes = Vec::with_capacity(self.quotes.quotes.len());
        for (quote, analytics) in self
            .quotes
            .quotes
            .drain(..)
            .zip(std::mem::take(&mut self.analytics))
        {
            if listed(&quote.contract) {
                kept_quotes.push(quote);
                kept_analytics.push(analytics);
            } else {
                dropped.push(quote.contract.to_tos_code());
            }
        }
        self.quotes.quotes = kept_quotes;
        self.analytics = kept_analytics;
        if !dropped.is_empty() {
            self.warnings
                .retain(|w| w.contract().is_none_or(|c| !dropped.iter().any(|d| d == c)));
        }
        self
    }
}

/// A chain the ladder could not list or quote, as the frozen
/// `chain-unavailable` problem. The detail is the ladder's own sentences —
/// one per provider skipped or failed — joined with "; ", so the SPA can show
/// exactly which sources were tried and why each said no.
fn chain_problem(err: &MarketDataError) -> ApiError {
    ApiError::chain_unavailable(reasons_of(err))
}

/// A ladder's failure as one line: every provider's sentence, `"; "`-joined.
fn reasons_of(err: &MarketDataError) -> String {
    match err {
        MarketDataError::AllSourcesFailed { reasons, .. } if !reasons.is_empty() => {
            reasons.join("; ")
        }
        other => other.to_string(),
    }
}

/// `XSP chain built from SPXW ÷ 10 (<provider>: <reason>)`.
fn fallback_sentence(product: &str, proxy_root: &str, ratio: u32, reason: &str) -> String {
    format!("{product} chain built from {proxy_root} ÷ {ratio} ({reason})")
}

fn not_listed(product: &str, expiry: NaiveDate, root: &str) -> ApiError {
    ApiError::not_found(format!(
        "{root} {expiry} is not a listed {product} expiration"
    ))
}

/// Whether this run reads and writes `underlying.json` — see
/// [`crate::active_underlying`].
fn remembers_underlying(options: &AppOptions) -> bool {
    options.remember_underlying
        && options.saved_source == SavedSourcePolicy::Honour
        && !options.demo
}

/// The `LoadOptions` every assembly of the book uses. The valuation date
/// is the pinned one, else the **New York** date of the injected clock —
/// never the UTC date, which from 19:00/20:00 New York time would already
/// count every leg expiring today as expired (see [`book::market_date`]).
///
/// `at` is time travel's instant (`None` = live, exactly the options a live
/// read has always used): the valuation date becomes `at`'s New York date —
/// over a pinned [`AppOptions::valuation_date`] too, since the trader asked
/// to look at that day — and `as_of` cuts the rows off at `at`
/// ([`wingspan_core::legs::assemble_as_of`]), its `local` reading taken on
/// the `[trades] timezone` clock the `Key` instants are written in.
fn load_options(
    config: &Config,
    options: &AppOptions,
    at: Option<DateTime<Utc>>,
) -> Result<LoadOptions, StartupError> {
    let timezone = config.trades.timezone()?;
    Ok(LoadOptions {
        timezone,
        valuation_date: Some(valuation_date_for(options, at)),
        as_of: at.map(|at| wingspan_core::book::AsOf {
            date: book::market_date(at),
            local: at.with_timezone(&timezone).naive_local(),
        }),
        ..LoadOptions::default()
    })
}

/// The New York date of time travel's instant, else the pinned valuation
/// date, else the market date of the present.
fn valuation_date_for(options: &AppOptions, at: Option<DateTime<Utc>>) -> NaiveDate {
    at.map_or_else(
        || {
            options
                .valuation_date
                .unwrap_or_else(|| book::market_date(options.clock.now()))
        },
        book::market_date,
    )
}

/// What a Legs text parses as, decided by where it came from.
fn origin_of(reference: &SourceRef) -> RowOrigin {
    match reference {
        SourceRef::Sheet { .. } => RowOrigin::Sheet,
        SourceRef::Csv { .. } | SourceRef::Manual => RowOrigin::Csv,
    }
}

/// Assemble the retained text as of `at` (`None` = live) — the one function
/// every time-travel book goes through, so the book a time change publishes
/// and the book a load publishes while travelling are built identically.
///
/// The rows' read date ([`LegSourceInfo::as_of`], the open date of a row
/// that has none) is always the **present's** valuation date, whatever `at`
/// is: it is a fact about when the rows were read, and trade ids are minted
/// from open dates, so moving it would change an undated trade's id under
/// the SPA's selection. Live (`at = None`) this is byte for byte what a
/// source's own load assembles. No text — nothing loaded, or an empty
/// source — is [`book::empty`].
fn assemble(
    config: &Config,
    options: &AppOptions,
    retained: Option<&Retained>,
    at: Option<DateTime<Utc>>,
) -> Book {
    let load_opts = load_options(config, options, at).unwrap_or_default();
    let Some(retained) = retained else {
        return book::empty(&load_opts);
    };
    let info = LegSourceInfo {
        label: retained.label.clone(),
        as_of: valuation_date_for(options, None),
        timezone: load_opts.timezone,
    };
    let (book, _summary, parse_warnings) =
        source::book_from_csv(&retained.text, retained.origin, info, &load_opts);
    with_parse_warnings(book, parse_warnings)
}

/// Decide which trade source wins, and build it — the one place precedence
/// is decided.
///
/// Precedence, highest first:
///
/// 1. The saved record, under [`SavedSourcePolicy::Honour`] — a sheet or CSV
///    that cannot be resolved or built at all (a `Manual` record, say, or one
///    naming a URL/path that no longer parses) is dropped; otherwise a saved
///    source is kept even when it cannot currently be fetched (stale is still
///    the right thing to show) rather than silently falling back to
///    something else.
/// 2. `options.source_override` — `--demo`'s fixtures, or a CLI argument.
/// 3. `[trades]`'s configured default, first non-empty of `sheet_url`, then
///    `csv_path`.
/// 4. Nothing: an honest empty book.
///
/// A rung that is skipped because it was unusable carries exactly one
/// sentence forward as [`Resolved::note`] — the more specific, actionable
/// fact wins when more than one rung has something to say.
fn resolve_source(config: &Config, options: &AppOptions, saved: Option<&SavedSource>) -> Resolved {
    if options.saved_source == SavedSourcePolicy::Honour {
        if let Some(stored) = saved {
            match resolve_saved(config, stored) {
                Ok(resolved) => return resolved,
                Err(note) => {
                    let mut fallback = resolve_configured(config, options);
                    fallback.note = Some(note);
                    return fallback;
                }
            }
        }
    }
    resolve_configured(config, options)
}

/// Rung 1: the saved record, when it is still usable.
fn resolve_saved(config: &Config, stored: &SavedSource) -> Result<Resolved, String> {
    let reference = stored.request.resolve(&config.trades.tab).map_err(|err| {
        format!(
            "ignoring the saved trade source: {}; using the configured source",
            err.detail()
        )
    })?;
    let source = source::build(&reference, &config.trades).map_err(|err| {
        format!(
            "ignoring the saved trade source: {}; using the configured source",
            err.detail()
        )
    })?;
    let kind = match &reference {
        SourceRef::Sheet { .. } => SourceKind::Sheet,
        SourceRef::Csv { .. } => SourceKind::Csv,
        // `source::build` already refuses `Manual` above.
        SourceRef::Manual => unreachable!("build() refuses a manual source"),
    };
    Ok(Resolved {
        source: Some(source),
        kind,
        chosen_at: stored.chosen_at,
        note: None,
    })
}

/// Rungs 2-4: `options.source_override`, then `[trades]`'s configured
/// default, then nothing.
fn resolve_configured(config: &Config, options: &AppOptions) -> Resolved {
    if let Some(reference) = &options.source_override {
        match source::build(reference, &config.trades) {
            Ok(source) => {
                let kind = if options.demo {
                    SourceKind::Demo
                } else {
                    SourceKind::Config
                };
                return Resolved {
                    source: Some(source),
                    kind,
                    chosen_at: None,
                    note: None,
                };
            }
            // Never actually reachable in practice — an override is never a
            // `Manual` reference — but a source that cannot be built is no
            // more usable than one that was never configured.
            Err(_) => return resolve_config_default(config),
        }
    }
    resolve_config_default(config)
}

/// Rungs 3-4: `[trades] sheet_url`, else `csv_path`, else nothing.
fn resolve_config_default(config: &Config) -> Resolved {
    let trades = &config.trades;
    let request = if trades.sheet_url.is_empty() {
        trades
            .resolved_csv_path()
            .map(|path| SourceRequest::Csv { path })
    } else {
        Some(SourceRequest::Sheet {
            url: trades.sheet_url.clone(),
            tab: Some(trades.tab.clone()),
        })
    };
    let Some(request) = request else {
        return Resolved {
            source: None,
            kind: SourceKind::Empty,
            chosen_at: None,
            note: None,
        };
    };
    let built = request
        .resolve(&trades.tab)
        .and_then(|reference| source::build(&reference, trades));
    match built {
        Ok(source) => Resolved {
            source: Some(source),
            kind: SourceKind::Config,
            chosen_at: None,
            note: None,
        },
        Err(err) => Resolved {
            source: None,
            kind: SourceKind::Empty,
            chosen_at: None,
            note: Some(format!(
                "the configured trade source is unusable ({}); showing no book",
                err.detail()
            )),
        },
    }
}

/// Read `resolved` into a book — the one function boot, reload, a source
/// change and a scheduled refetch all go through.
///
/// `prefer_cache` is boot's own knob: when set, a cacheable source with a
/// trustworthy cache on disk is read from there instead of the network, and
/// [`LoadedSource::fetch_due`] comes back `true` so the caller knows to
/// schedule an immediate live fetch rather than waiting for the next poll
/// tick. A cache is consulted the same way when a *live* read fails — see
/// the `Err` arm below — except that path never sets `fetch_due`, because it
/// only ever runs from inside an attempt that already tried to fetch live.
///
/// `at` is time travel's instant (`None` = live). The source itself is
/// always read live — what it holds does not depend on the instant — and
/// while travelling the book published is its text re-assembled as of `at`
/// ([`assemble`]), so a load while travelling (a commit's re-read, an
/// account switch, a scheduled refetch) can never put the present's book on
/// screen.
async fn read_source(
    config: &Config,
    options: &AppOptions,
    state_dir: &Path,
    resolved: &Resolved,
    prefer_cache: bool,
    at: Option<DateTime<Utc>>,
) -> Result<LoadedSource, SourceError> {
    let load_opts =
        load_options(config, options, None).map_err(|e| SourceError::Internal(e.to_string()))?;

    let Some(source) = resolved.source.as_ref() else {
        let load_opts =
            load_options(config, options, at).map_err(|e| SourceError::Internal(e.to_string()))?;
        return Ok(LoadedSource {
            active: ActiveSource {
                source: None,
                kind: resolved.kind,
                chosen_at: resolved.chosen_at,
                fetched_at: None,
                stale: false,
                detail: None,
                legs: 0,
                rows_skipped: 0,
            },
            book: book::empty(&load_opts),
            digest: None,
            note: resolved.note.clone(),
            fetch_due: false,
            retained: None,
        });
    };

    let reference = source.reference();
    // The bundled demo book must never overwrite — or be overwritten by —
    // the user's own cached sheet.
    let cacheable = config.trades.cache
        && resolved.kind != SourceKind::Demo
        && matches!(
            reference,
            Some(SourceRef::Sheet { .. } | SourceRef::Csv { .. })
        );

    if prefer_cache && cacheable {
        if let Some(cached) = reference.as_ref().and_then(|r| cache::read(state_dir, r)) {
            let loaded = book_from_cached(config, options, resolved, source, &cached, None, at);
            return Ok(LoadedSource {
                fetch_due: true,
                ..loaded
            });
        }
    }

    match source.load(&load_opts).await {
        Ok(load) => {
            let fetched_at = options.clock.now();
            let legs = load.summary.as_ref().map_or(0, |s| s.legs);
            let rows_skipped = load.summary.as_ref().map_or(0, |s| s.rows_skipped);
            let digest = load.text.as_deref().map(cache::digest);
            if cacheable {
                if let (Some(reference), Some(text)) = (reference.as_ref(), load.text.as_deref()) {
                    if let Err(err) = cache::write(state_dir, reference, text, fetched_at) {
                        tracing::warn!("could not cache the trade source: {err}");
                    }
                }
            }
            // The label the source assembled its rows under (a demo book's
            // rows carry its file's, not "demo book"), so a re-assembly
            // reproduces the load exactly.
            let label = match &load.book.origin {
                book::BookOrigin::Legs(info) => info.label.clone(),
                book::BookOrigin::Folder(_) | book::BookOrigin::Empty => source.label(),
            };
            let retained = load.text.map(|text| {
                Arc::new(Retained {
                    text,
                    origin: reference.as_ref().map_or(RowOrigin::Csv, origin_of),
                    label,
                })
            });
            let book = match (at, &retained) {
                (Some(at), Some(retained)) => assemble(config, options, Some(retained), Some(at)),
                _ => with_parse_warnings(load.book, load.warnings),
            };
            Ok(LoadedSource {
                active: ActiveSource {
                    source: Some(Arc::clone(source)),
                    kind: resolved.kind,
                    chosen_at: resolved.chosen_at,
                    fetched_at: Some(fetched_at),
                    stale: false,
                    detail: None,
                    legs,
                    rows_skipped,
                },
                book,
                digest,
                note: resolved.note.clone().or(load.note),
                fetch_due: false,
                retained,
            })
        }
        Err(err) => {
            if cacheable {
                if let Some(cached) = reference.as_ref().and_then(|r| cache::read(state_dir, r)) {
                    let detail = err.detail().to_string();
                    return Ok(book_from_cached(
                        config,
                        options,
                        resolved,
                        source,
                        &cached,
                        Some(detail),
                        at,
                    ));
                }
            }
            Err(err)
        }
    }
}

/// Fold a load's PARSE warnings into the book that load produced.
///
/// [`source::book_from_csv`] hands the two halves back separately, because
/// `probe_trade_source` reports them as one list and everything else wants
/// them attached to the book. Once a book is *published*, `/warnings`,
/// Data health and every per-trade warning list read `book.warnings` and
/// nothing else — so dropping the parse half here would silently hide
/// `sheet_row_skipped`, `sheet_leg_unpriced` and their siblings from a
/// committed source while a probe of the very same CSV showed them. Parse
/// first, then assembly, matching [`source::probe`]'s order.
fn with_parse_warnings(mut book: Book, parse: Vec<Warning>) -> Book {
    if parse.is_empty() {
        return book;
    }
    let assembly = std::mem::take(&mut book.warnings);
    book.warnings = parse;
    book.warnings.extend(assembly);
    book
}

/// Build a [`LoadedSource`] from a trustworthy [`cache::Cached`] copy — the
/// shared tail of [`read_source`]'s two cache-fallback paths (boot's
/// `prefer_cache`, and a live read that failed).
///
/// `at` is time travel's instant, as for [`read_source`]: the cached text is
/// assembled through [`assemble`], live or as of `at`.
fn book_from_cached(
    config: &Config,
    options: &AppOptions,
    resolved: &Resolved,
    source: &Arc<dyn TradeSource>,
    cached: &cache::Cached,
    detail: Option<String>,
    at: Option<DateTime<Utc>>,
) -> LoadedSource {
    let origin = origin_of(&cached.meta.source);
    let load_opts = load_options(config, options, None).unwrap_or_default();
    let label = source.label();
    let info = LegSourceInfo {
        label: label.clone(),
        as_of: valuation_date_for(options, None),
        timezone: load_opts.timezone,
    };
    let (book, summary, parse_warnings) =
        source::book_from_csv(&cached.text, origin, info, &load_opts);
    let retained = Arc::new(Retained {
        text: cached.text.clone(),
        origin,
        label: label.clone(),
    });
    let book = match at {
        None => with_parse_warnings(book, parse_warnings),
        Some(at) => assemble(config, options, Some(&retained), Some(at)),
    };
    let stamp = cached.meta.fetched_at.format("%Y-%m-%d %H:%M UTC");
    let note = match &detail {
        Some(detail_text) => format!("{detail_text}; showing the cached copy from {stamp}"),
        None => format!("showing the cached copy of {label} from {stamp}"),
    };
    LoadedSource {
        active: ActiveSource {
            source: Some(Arc::clone(source)),
            kind: resolved.kind,
            chosen_at: resolved.chosen_at,
            fetched_at: Some(cached.meta.fetched_at),
            stale: true,
            detail,
            legs: summary.legs,
            rows_skipped: summary.rows_skipped,
        },
        book,
        digest: Some(cached.meta.sha256.clone()),
        note: Some(note),
        fetch_due: false,
        retained: Some(retained),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo as testing;

    #[tokio::test]
    async fn the_fixture_book_loads_six_open_and_two_closed() {
        let state = testing::demo_state().await;
        let book = state.book();
        assert_eq!(book.book.open_trades().count(), 6);
        assert_eq!(book.book.closed_trades().count(), 2);
        assert!(book.positions.contains_key("bsh-2026-07-14"));
        assert!(!book.contracts.is_empty());
    }

    #[tokio::test]
    async fn selecting_an_unknown_id_is_a_404_not_a_silent_drop() {
        let state = testing::demo_state().await;
        let book = state.book();
        let err = book.select(&["nope".to_string()]).unwrap_err();
        assert_eq!(err.kind, crate::error::ErrorKind::NotFound);
        assert!(book.select(&["m1-2026-07-14".to_string()]).is_ok());
    }

    /// The ledger cut-off follows the snapshot, not the travel clock: the two
    /// are moved one after the other by a switch (going Live unpins before
    /// the historical snapshot is replaced; a move between past instants pins
    /// the new one before its snapshot is published), and a reader caught in
    /// between must never price a historical snapshot with no cut-off (the
    /// whole ledger, the snapshot's future included) or another instant's.
    #[tokio::test]
    async fn the_ledger_cut_off_is_the_snapshots_own_instant() {
        use chrono::TimeZone;
        let state = testing::demo_state().await;
        assert_eq!(state.priced().unwrap().quotes.cutoff(), None);
        let at = chrono_tz::America::New_York
            .with_ymd_and_hms(2026, 8, 25, 14, 0, 0)
            .unwrap()
            .with_timezone(&Utc);
        state.set_time(Some(at)).await.unwrap();
        assert_eq!(state.priced().unwrap().quotes.cutoff(), Some(at));

        // The go-Live window: the clock unpinned, the snapshot still at `at`.
        state.travel.pin(None);
        assert_eq!(state.priced().unwrap().quotes.cutoff(), Some(at));
        // A forward move's window: the clock at a later instant first.
        state.travel.pin(Some(at + chrono::Duration::days(1)));
        assert_eq!(state.priced().unwrap().quotes.cutoff(), Some(at));

        // Once the snapshot is live again, so is the cut-off — whatever the
        // clock says.
        state.travel.pin(Some(at));
        state.market.leave_history();
        assert!(!state.market.in_history());
        assert_eq!(state.priced().unwrap().quotes.cutoff(), None);
    }

    #[tokio::test]
    async fn the_priced_market_is_cached_by_snapshot_identity() {
        let state = testing::demo_state().await;
        let first = state.priced().unwrap();
        let second = state.priced().unwrap();
        assert!(Arc::ptr_eq(&first, &second), "re-solved the surface");
    }

    /// A Legs book has no account statement behind it, so the `statement`
    /// option rung is dark and says so — the honest end state of decision 11.
    #[tokio::test]
    async fn the_statement_rung_is_dark_on_a_legs_book() {
        let state = testing::demo_state().await;
        assert!(state.book().book.latest_statement().is_none());
        assert!(!state.statement_source().is_ready());
        assert!(state
            .statement_source()
            .reason()
            .contains("no account statement"));
    }

    /// The ledger is what makes the rung usable tomorrow, so a published
    /// snapshot has to land in it under its own session.
    #[tokio::test]
    async fn a_published_snapshot_is_filed_under_its_own_session() {
        let state = testing::demo_state().await;
        let snapshot = state.snapshot().expect("the fixture refresh succeeded");
        assert_eq!(
            state
                .closes()
                .for_underlying("SPX")
                .snapshot_date(&snapshot),
            Some(NaiveDate::from_ymd_opt(2026, 8, 31).unwrap()),
        );
        // The 12:00 New York fixture print is today's, not the statement's.
        assert_eq!(
            state
                .closes()
                .for_underlying("SPX")
                .get(NaiveDate::from_ymd_opt(2026, 8, 31).unwrap()),
            Some(7750.0)
        );
        assert!(state
            .closes()
            .for_underlying("SPX")
            .get(NaiveDate::from_ymd_opt(2026, 8, 28).unwrap())
            .is_none());
    }

    #[tokio::test]
    async fn reload_broadcasts_and_recounts() {
        let state = testing::demo_state().await;
        let mut rx = state.subscribe();
        let count = state.reload(TradesChangedReason::Reload).await.unwrap();
        assert_eq!(count, 6, "the open trades, as `POST /reload` reports them");
        assert_eq!(state.book().book.trades.len(), 8, "open and closed alike");
        assert_eq!(
            rx.try_recv().unwrap(),
            ServerEvent::TradesChanged {
                reason: TradesChangedReason::Reload
            }
        );
    }
}
