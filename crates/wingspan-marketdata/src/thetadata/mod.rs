//! Theta Data, through the user's own Theta Terminal on this machine.
//!
//! The Theta Terminal is a local Java process that holds the user's Theta
//! Data login and answers plain HTTP GETs on `http://127.0.0.1:25503/v3`. So
//! this client has **no credentials at all** — nothing to read, refresh,
//! redact or lose — and its one setting besides the greeks choice is the
//! terminal's address. It is the first rung of both default ladders and the
//! only live provider that can also answer *history*.
//!
//! What it asks, and only ever asks (the closed set, [`Endpoint`]):
//!
//! * **an index level** — `/index/snapshot/price` (SPX, XSP, NDX, RUT), with
//!   the day change taken from the prior session's `/index/history/eod` close
//!   (cached per symbol and day), and — only when the Model tab asks — the
//!   day's open, high and low from `/index/snapshot/ohlc`;
//! * **a stock's price** — `/stock/snapshot/quote` with `/stock/snapshot/ohlc`
//!   beside it, on the real-time venue (`nqb`) first and on the 15-minute
//!   delayed one (`utp_cta`) for a plan that refuses it; see `stock.rs`. The
//!   bar's open, high and low are kept, so its day range costs no request;
//! * **the book's quotes** — ONE whole-expiry `/option/snapshot/quote` per
//!   `(root, expiry)` the book holds, filtered to the requested contracts, so
//!   a refresh costs as many requests as the book has expiries, not legs;
//! * **the chain** — `/option/list/expirations` for each root of the underlying
//!   (`SPX` and `SPXW`; `XSP`; `AAPL`), then the
//!   whole-expiry snapshot plus best-effort `/option/snapshot/ohlc` (volume)
//!   and `/option/snapshot/open_interest` (cached per market day);
//! * **greeks** — only when `[thetadata] greeks = "thetadata"`: one
//!   whole-expiry `/option/snapshot/greeks/all` per group, falling back for
//!   the life of the client to `/greeks/first_order` the first time `all`
//!   refuses it (Options Standard has no gamma; HTTP 403 on a real terminal, 471 in the vendor's documentation — see [`is_tier_refusal`]). In `computed` mode **no
//!   greeks request is ever made**;
//! * **the past** — see `history.rs` (at-time quotes, the contract list of a
//!   date, historical greeks).
//!
//! Three things this module invites getting wrong, said plainly:
//!
//! * **`/v3/terminal/shutdown` kills the terminal.** There is no way to ask
//!   for it: no [`Endpoint`] spells it, no function here takes a path, and the
//!   base URL may carry no path but `/v3` ([`normalize_base_url`]).
//! * **Units.** Theta Data quotes vega (and rho) per 1.00 of vol — "divide by
//!   100" — so Wingspan's per-vol-point vega is `vega / 100`
//!   ([`VEGA_DIVISOR`]). Theta is per calendar day already (inferred from the
//!   vendor samples, unverified live) and delta/gamma are per index point.
//!   `wingspan-cli thetadata-check` prints both sides so a unit mistake is a
//!   ratio of 100 or 365 on the screen, not a silent error.
//! * **`iv_hint` is never set.** The IV solver seeds from it, and a seed moves
//!   the solved vol in the tenth decimal — the risk graph would then differ
//!   between the two greeks settings, which must be byte-identical. Theta
//!   Data's `implied_vol` only decides whether a greeks row is usable.
//!
//! Errors are sentences the user reads verbatim: "Theta Terminal is not
//! running at …" for a refused connection, the subscription a refusal (403/471) means is
//! missing, and so on (the table is [`ThetaData::status_error`]). 429 and 571
//! are retried with the shared deterministic backoff, under an in-client
//! semaphore ([`DEFAULT_MAX_IN_FLIGHT`], Options Standard's four), and
//! nothing else is retried. `health()` never does I/O; [`ThetaData::probe`]
//! is the explicit check Diagnostics runs.

pub mod check;
mod endpoint;
mod history;
mod live;
mod stock;
mod url;
pub(crate) mod wire;

use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use wingspan_core::contract::{settlement_for_root, weekly_root, OptionContract, Right};
use wingspan_core::market::Health;

use crate::clock::{system_clock, Clock};
use crate::error::{MarketDataError, Result};
use crate::http::{backoff, retry_after, truncate};
use crate::provider::THETADATA;
use crate::source::DayRange;

pub use check::{CheckOutcome, EndpointCheck, GreekComparison, GreeksCrossCheck, SelfCheckReport};
pub use endpoint::Endpoint;
pub(crate) use endpoint::Query;
pub use history::{GREEKS_SINGLY_MAX, QUOTES_SINGLY_MAX};
pub use url::normalize_base_url;

/// The terminal's documented default address.
pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:25503/v3";
/// Part of every base URL: the v3 API. A v2 terminal answers 410.
pub const API_PREFIX: &str = "/v3";
/// |iv_error| at or above this makes a greeks row unusable.
pub const IV_ERROR_MAX: f64 = 0.1;
/// Theta Data quotes vega (and rho) per 1.00 of vol: "divide by 100".
pub const VEGA_DIVISOR: f64 = 100.0;
/// Concurrent requests: Options Standard's account-wide limit.
pub const DEFAULT_MAX_IN_FLIGHT: usize = 4;
/// Snapshots, listings, the EOD report.
pub const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);
/// At-time and historical requests (the vendor's own samples use 60 s).
pub const HISTORY_TIMEOUT: Duration = Duration::from_secs(60);
/// Short, so "the terminal is not running" is known at once.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Every request [`ThetaData::probe`] makes.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// Retries after a 429 or a 571 (nothing else is retried).
pub const MAX_RETRIES: u32 = 3;
pub const BACKOFF_BASE: Duration = Duration::from_millis(500);
pub const BACKOFF_MAX: Duration = Duration::from_secs(4);
/// Entries the history cache keeps (`history.rs`). An entry is one answer:
/// a whole expiry, or — for a book's own legs, which are asked for one
/// contract at a time — a single contract's quote or greeks, so a step
/// through the bar is a few dozen small entries.
pub const HISTORY_CACHE_ENTRIES: usize = 4096;
/// Rows (contracts, index prints, expirations) the history cache keeps in
/// all. A whole-expiry entry is 1–2 thousand contracts at a few hundred
/// bytes each for a near SPXW expiry, so the entry count alone would let a
/// long time-travel session hold 100+ MB; this keeps it to roughly
/// 10–20 MB, which is still a few dozen whole chains (or every
/// single-contract answer the entry bound allows).
pub const HISTORY_CACHE_ROWS: usize = 60_000;

/// The detail of a refused connection starts with this.
const NOT_RUNNING: &str = "Theta Terminal is not running at ";

/// Whether an HTTP status is the terminal refusing a request because the
/// subscription's tier does not cover it. The vendor's documentation says
/// 471; a real v3 terminal (seen 2026-12-14) answers **403**, with a sentence
/// of its own ("Requesting an option endpoint requiring a professional
/// subscription, but you only have a STANDARD subscription…"), for an
/// endpoint above the tier and for a date before the tier's first one alike.
/// Both statuses mean the same thing everywhere in this client.
#[must_use]
pub const fn is_tier_refusal(status: u16) -> bool {
    matches!(status, 403 | 471)
}

/// [`is_tier_refusal`] of an error.
pub(crate) fn refused(err: &MarketDataError) -> bool {
    matches!(err, MarketDataError::Http { status, .. } if is_tier_refusal(*status))
}

// ------------------------------------------------------------- settings

/// `[thetadata] greeks`: whose displayed greeks the user wants.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GreeksMode {
    /// Wingspan's own, from its solved IVs — today's behaviour, the default.
    #[default]
    Computed,
    /// Theta Data's, where it provides them; the rest computed.
    ThetaData,
}

impl GreeksMode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            GreeksMode::Computed => "computed",
            GreeksMode::ThetaData => "thetadata",
        }
    }
}

impl std::fmt::Display for GreeksMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for GreeksMode {
    type Err = String;

    fn from_str(raw: &str) -> std::result::Result<Self, Self::Err> {
        match raw.trim() {
            "computed" => Ok(GreeksMode::Computed),
            "thetadata" => Ok(GreeksMode::ThetaData),
            other => Err(format!(
                "{other:?} is not a greeks setting; use \"computed\" or \"thetadata\""
            )),
        }
    }
}

/// Which greeks endpoint the subscription allows, learnt from the answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GreeksTier {
    /// `/greeks/all` answered: Options Pro — gamma from Theta Data.
    All,
    /// `/greeks/all` was refused, `first_order` answered: Options Standard.
    FirstOrder,
    /// `first_order` was refused too: no greeks subscription (sticky).
    Unavailable,
}

impl GreeksTier {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            GreeksTier::All => "all",
            GreeksTier::FirstOrder => "first_order",
            GreeksTier::Unavailable => "unavailable",
        }
    }
}

/// What `/terminal/mdds/status` says about the terminal's link to Theta Data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MddsStatus {
    Connected,
    /// Logged in badly, or another terminal took the session: restart it.
    Unverified,
    Disconnected,
    Error,
    Other(String),
}

impl MddsStatus {
    /// Trimmed, case-insensitive: CONNECTED | UNVERIFIED | DISCONNECTED |
    /// ERROR, else `Other(raw)`.
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        match trimmed.to_ascii_uppercase().as_str() {
            "CONNECTED" => MddsStatus::Connected,
            "UNVERIFIED" => MddsStatus::Unverified,
            "DISCONNECTED" => MddsStatus::Disconnected,
            "ERROR" => MddsStatus::Error,
            _ => MddsStatus::Other(trimmed.to_string()),
        }
    }

    /// `"CONNECTED"`, …, or the raw text.
    #[must_use]
    pub fn as_wire(&self) -> &str {
        match self {
            MddsStatus::Connected => "CONNECTED",
            MddsStatus::Unverified => "UNVERIFIED",
            MddsStatus::Disconnected => "DISCONNECTED",
            MddsStatus::Error => "ERROR",
            MddsStatus::Other(raw) => raw,
        }
    }

    /// The Diagnostics "terminal" sentence for a terminal that answered.
    fn sentence(&self) -> String {
        match self {
            MddsStatus::Connected => "reachable; MDDS CONNECTED to Theta Data".to_string(),
            MddsStatus::Unverified => "reachable, but MDDS is UNVERIFIED — restart the Theta \
                                       Terminal (its login was not accepted, or another \
                                       terminal took the session over)"
                .to_string(),
            MddsStatus::Disconnected => "reachable, but MDDS is DISCONNECTED — the terminal has \
                                         lost its connection to Theta Data"
                .to_string(),
            MddsStatus::Error => {
                "reachable, but MDDS reports ERROR — restart the Theta Terminal".to_string()
            }
            MddsStatus::Other(raw) => format!("reachable, but MDDS says {raw}"),
        }
    }
}

/// Everything the client needs. No secrets: the terminal holds the login.
#[derive(Debug, Clone, PartialEq)]
pub struct ThetaDataConfig {
    /// Normalized: always ends in `/v3`, never a trailing `/`.
    pub base_url: String,
    pub greeks: GreeksMode,
    pub snapshot_timeout: Duration,
    pub history_timeout: Duration,
    pub connect_timeout: Duration,
    /// Floored at 1.
    pub max_in_flight: usize,
    pub max_retries: u32,
    pub backoff_base: Duration,
    pub backoff_max: Duration,
    pub history_cache_entries: usize,
    /// The history cache's second bound, in rows ([`HISTORY_CACHE_ROWS`]).
    pub history_cache_rows: usize,
}

impl Default for ThetaDataConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            greeks: GreeksMode::Computed,
            snapshot_timeout: SNAPSHOT_TIMEOUT,
            history_timeout: HISTORY_TIMEOUT,
            connect_timeout: CONNECT_TIMEOUT,
            max_in_flight: DEFAULT_MAX_IN_FLIGHT,
            max_retries: MAX_RETRIES,
            backoff_base: BACKOFF_BASE,
            backoff_max: BACKOFF_MAX,
            history_cache_entries: HISTORY_CACHE_ENTRIES,
            history_cache_rows: HISTORY_CACHE_ROWS,
        }
    }
}

impl ThetaDataConfig {
    /// [`normalize_base_url`]`(raw)` then the defaults. `Err` is the
    /// normalizer's reason.
    pub fn new(base_url: &str) -> std::result::Result<Self, String> {
        Ok(Self {
            base_url: normalize_base_url(base_url)?,
            ..Self::default()
        })
    }

    #[must_use]
    pub fn with_greeks(mut self, mode: GreeksMode) -> Self {
        self.greeks = mode;
        self
    }

    /// Tests: a wiremock / fake URI with or without `/v3`. Normalizes; on an
    /// invalid URL keeps the raw string trimmed of a trailing `/`.
    #[must_use]
    pub fn with_base_url(mut self, raw: impl AsRef<str>) -> Self {
        let raw = raw.as_ref();
        self.base_url = normalize_base_url(raw)
            .unwrap_or_else(|_| raw.trim().trim_end_matches('/').to_string());
        self
    }

    #[must_use]
    pub fn with_timeouts(mut self, snapshot: Duration, history: Duration) -> Self {
        self.snapshot_timeout = snapshot;
        self.history_timeout = history;
        self
    }

    #[must_use]
    pub fn with_max_in_flight(mut self, n: usize) -> Self {
        self.max_in_flight = n.max(1);
        self
    }

    #[must_use]
    pub fn with_retries(mut self, max_retries: u32, base: Duration, max: Duration) -> Self {
        self.max_retries = max_retries;
        self.backoff_base = base;
        self.backoff_max = max;
        self
    }
}

// --------------------------------------------------------------- status

/// What the client last learnt, for `health()`, Settings and Diagnostics.
/// Never does I/O to produce; nothing in it is secret.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ThetaDataStatus {
    pub base_url: String,
    pub greeks: GreeksMode,
    /// `None` until a greeks endpoint has answered or refused.
    pub greeks_tier: Option<GreeksTier>,
    /// Last spot failure sentence; cleared by a spot success.
    pub spot_error: Option<String>,
    /// Last options failure (quotes, listing, chain, history); cleared by an
    /// options success.
    pub options_error: Option<String>,
    /// Why greeks are not Theta Data's (first_order refused, timeout, 5xx,
    /// decode); cleared by a greeks success. Never set by a refused `/greeks/all`.
    pub greeks_error: Option<String>,
    /// Set while the stock price being served is the delayed one, as the
    /// sentence the user reads (`"AAPL price is 15 minutes delayed (your Theta
    /// Data stock plan)"`); cleared by a real-time stock price and by an index
    /// spot. Not an error: the price is used.
    pub delayed_spot: Option<String>,
    pub last_success: Option<DateTime<Utc>>,
    /// The last failed request could not connect at all.
    pub unreachable: bool,
    pub max_in_flight: usize,
}

impl ThetaDataStatus {
    fn empty(config: &ThetaDataConfig) -> Self {
        Self {
            base_url: config.base_url.clone(),
            greeks: config.greeks,
            greeks_tier: None,
            spot_error: None,
            options_error: None,
            greeks_error: None,
            delayed_spot: None,
            last_success: None,
            unreachable: false,
            max_in_flight: config.max_in_flight.max(1),
        }
    }

    /// unreachable → `Unavailable`; else an options or spot failure →
    /// `Degraded` (options first); else, in `thetadata` greeks mode, a greeks
    /// failure → `Degraded("greeks are computed by Wingspan: …")`; else
    /// `Ready`. A delayed stock price is `Degraded` too, joined to whichever
    /// of those applies: it is true at the same time, and hiding either would
    /// hide why the numbers look the way they do.
    #[must_use]
    pub fn health(&self) -> Health {
        if self.unreachable {
            return Health::Unavailable(
                self.spot_error
                    .clone()
                    .or_else(|| self.options_error.clone())
                    .unwrap_or_else(|| {
                        format!("{THETADATA} is unreachable: {NOT_RUNNING}{}", self.base_url)
                    }),
            );
        }
        let failure = self
            .options_error
            .as_ref()
            .or(self.spot_error.as_ref())
            .cloned()
            .or_else(|| {
                (self.greeks == GreeksMode::ThetaData)
                    .then_some(self.greeks_error.as_ref())
                    .flatten()
                    .map(|reason| format!("greeks are computed by Wingspan: {reason}"))
            });
        match (failure, &self.delayed_spot) {
            (Some(failure), Some(delayed)) => Health::Degraded(format!("{failure}; {delayed}")),
            (Some(reason), None) => Health::Degraded(reason),
            (None, Some(delayed)) => Health::Degraded(delayed.clone()),
            (None, None) => Health::Ready,
        }
    }

    /// [`ThetaDataStatus::health`] of the archive: a delayed *live* price
    /// says nothing about a past instant's.
    #[must_use]
    pub fn history_health(&self) -> Health {
        Self {
            delayed_spot: None,
            ..self.clone()
        }
        .health()
    }
}

/// One subscription check of [`ThetaData::probe`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SubscriptionCheck {
    pub ok: bool,
    pub detail: String,
}

/// The explicit check Diagnostics / `doctor --probe` run.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ThetaDataProbe {
    pub base_url: String,
    /// The terminal answered HTTP at all.
    pub reachable: bool,
    /// `None` when unreachable or the status endpoint failed.
    pub mdds: Option<MddsStatus>,
    /// One sentence for the Diagnostics "terminal" row.
    pub terminal: String,
    /// `None` unless `subscriptions` was asked for (and the terminal is
    /// reachable).
    pub index: Option<SubscriptionCheck>,
    pub greeks: Option<SubscriptionCheck>,
}

// ---------------------------------------------------------------- cache

/// One contract of an expiry, by normalized strike and right — the part of a
/// history key (and of a greeks request) that narrows a whole expiry to one
/// contract.
pub(crate) type Leg = (Decimal, Right);

/// A key of the history cache: `(endpoint, symbol, expiration, leg, date,
/// time)`. `leg` is `None` for a whole-expiry answer (and for the index and
/// the listing) and the contract for a single-contract one, so the two never
/// answer for each other.
pub(crate) type HistoryKey = (
    Endpoint,
    String,
    Option<NaiveDate>,
    Option<Leg>,
    NaiveDate,
    NaiveTime,
);

/// The bounded LRU `history.rs` keeps the past in — the past never changes,
/// so stepping back and forth through it must not refetch.
///
/// Values are type-erased (`Arc<dyn Any>`) so each history call can keep
/// its own parsed rows; [`HistoryCache::get`] hands back the type that was
/// put, or nothing.
///
/// Two bounds: `capacity` entries, and `max_rows` rows in all (each entry
/// is put with its row count), because one entry can be a whole expiry.
pub(crate) struct HistoryCache {
    capacity: usize,
    max_rows: usize,
    rows: usize,
    tick: u64,
    entries: HashMap<HistoryKey, (u64, usize, Arc<dyn Any + Send + Sync>)>,
}

impl std::fmt::Debug for HistoryCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HistoryCache")
            .field("capacity", &self.capacity)
            .field("max_rows", &self.max_rows)
            .field("rows", &self.rows)
            .field("tick", &self.tick)
            .field("entries", &self.entries.len())
            .finish()
    }
}

#[allow(dead_code)] // the history half of the provider is its user
impl HistoryCache {
    fn new(capacity: usize, max_rows: usize) -> Self {
        Self {
            capacity,
            max_rows,
            rows: 0,
            tick: 0,
            entries: HashMap::new(),
        }
    }

    /// The value under `key` (marking it recently used), if it is a `T`.
    pub(crate) fn get<T: Any + Send + Sync>(&mut self, key: &HistoryKey) -> Option<Arc<T>> {
        self.tick += 1;
        let tick = self.tick;
        let (used, _, value) = self.entries.get_mut(key)?;
        *used = tick;
        Arc::clone(value).downcast::<T>().ok()
    }

    /// Remember `value` (`rows` rows of it) under `key`, evicting the least
    /// recently used entries until both bounds hold. A capacity of 0 keeps
    /// nothing, and neither does a value larger than the whole row budget.
    pub(crate) fn put<T: Any + Send + Sync>(
        &mut self,
        key: HistoryKey,
        value: Arc<T>,
        rows: usize,
    ) {
        let rows = rows.max(1);
        if self.capacity == 0 || rows > self.max_rows {
            return;
        }
        self.tick += 1;
        if let Some((_, old, _)) = self.entries.remove(&key) {
            self.rows -= old;
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= self.capacity || self.rows + rows > self.max_rows)
        {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (used, _, _))| *used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some((_, old, _)) = self.entries.remove(&oldest) {
                self.rows -= old;
            }
        }
        self.rows += rows;
        self.entries.insert(key, (self.tick, rows, value));
    }

    /// Whether `key` is held, without marking it used.
    pub(crate) fn contains(&self, key: &HistoryKey) -> bool {
        self.entries.contains_key(key)
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Rows held in all.
    pub(crate) fn rows(&self) -> usize {
        self.rows
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Open interest of one `(root, expiry)`, keyed by `(strike, right)`, as of
/// one market day.
type OpenInterest = Arc<BTreeMap<(Decimal, Right), u64>>;

/// A kept open-interest answer: the market day it was fetched on, and —
/// for an answer that predates that day's report — when to ask again.
#[derive(Debug, Clone)]
struct CachedOpenInterest {
    day: NaiveDate,
    until: Option<DateTime<Utc>>,
    oi: OpenInterest,
}

// --------------------------------------------------------------- client

/// The Theta Terminal client: spot, option quotes, the chain, and history.
#[derive(Debug)]
pub struct ThetaData {
    config: ThetaDataConfig,
    /// `None` only if the HTTP client could not be built (see
    /// [`ThetaData::with_clock`]); every request then fails as a transport
    /// error and the ladder moves on.
    http: Option<reqwest::Client>,
    clock: Arc<dyn Clock>,
    /// At most `max_in_flight` requests at the terminal at once; a permit is
    /// released while a 429/571 backoff sleeps.
    semaphore: tokio::sync::Semaphore,
    status: ArcSwap<ThetaDataStatus>,
    /// Serializes the read-modify-write of `status`.
    status_edit: Mutex<()>,
    /// Held while the sticky greeks tier is being learnt, so concurrent
    /// groups spend one refused `/greeks/all` between them, not one each.
    tier_gate: tokio::sync::Mutex<()>,
    /// Outright failures (not a refusal) of a tier-learning `/greeks/all`; a group
    /// that waited at `tier_gate` while one happened does not repeat it.
    tier_failures: AtomicU64,
    /// History's own memo, used only while the live tier is unknown: a
    /// history `/greeks/all` was refused and `/greeks/first_order` answered
    /// the same request with rows, so history skips `/all`
    /// ([`ThetaData::greeks_for`]). Never read by the live path.
    history_first_order: AtomicBool,
    /// The real-time stock venue refused us, so stock prices come from the
    /// delayed one for the life of the client (a settings change builds a new
    /// client, so an upgraded plan is noticed then).
    stocks_delayed: AtomicBool,
    /// The day range of each stock's last day bar, from the request
    /// [`ThetaData::stock_spot`] makes anyway.
    stock_ranges: Mutex<BTreeMap<String, DayRange>>,
    /// Session closes, per symbol and date. Only `Some` answers are kept.
    eod: Mutex<BTreeMap<(String, NaiveDate), Decimal>>,
    /// Open interest per `(root, expiry)` and the market day it is for.
    open_interest: Mutex<HashMap<(String, NaiveDate), CachedOpenInterest>>,
    /// The past (`history.rs`).
    history_cache: Mutex<HistoryCache>,
}

/// One HTTP exchange, after any 429/571 retries.
#[derive(Debug)]
struct Exchange {
    status: u16,
    content_type: Option<String>,
    body: String,
    /// Requests sent, retries included.
    attempts: u32,
}

/// What [`ThetaData::raw`] saw: everything `thetadata-check` prints.
#[derive(Debug)]
#[allow(dead_code)] // read by the self-check (check.rs)
pub(crate) struct RawAnswer {
    pub status: Option<u16>,
    pub elapsed: Duration,
    pub content_type: Option<String>,
    /// `Ok(rows as JSON values)` on a 2xx JSON body (472 → `Ok(vec![])`);
    /// the mapped error otherwise.
    pub rows: Result<Vec<Value>>,
    /// The raw text body, for MddsStatus (text/plain) and for any non-2xx.
    pub text: Option<String>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ThetaData {
    /// Build a client. Never fails (like `Schwab::new`): a terminal that is
    /// not there is a health reason, not a constructor error.
    #[must_use]
    pub fn new(config: ThetaDataConfig) -> Self {
        Self::with_clock(config, system_clock())
    }

    #[must_use]
    pub fn with_clock(config: ThetaDataConfig, clock: Arc<dyn Clock>) -> Self {
        // Two things the defaults would get wrong for a terminal on this
        // machine. A redirect is never followed: the `Location` is the
        // answering host's to choose, so following one would leave the closed
        // set of read paths (`/v3/terminal/shutdown` is a GET). And no system
        // proxy: `http_proxy` in the desktop's environment would send the
        // loopback request out to a proxy that cannot reach the terminal.
        // If the builder fails, the client stays unbuilt rather than falling
        // back to a default one that would follow redirects.
        let http = reqwest::Client::builder()
            .connect_timeout(config.connect_timeout)
            .user_agent(concat!("wingspan/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .ok();
        let max_in_flight = config.max_in_flight.max(1);
        Self {
            status: ArcSwap::from_pointee(ThetaDataStatus::empty(&config)),
            semaphore: tokio::sync::Semaphore::new(max_in_flight),
            history_cache: Mutex::new(HistoryCache::new(
                config.history_cache_entries,
                config.history_cache_rows,
            )),
            config,
            http,
            clock,
            status_edit: Mutex::new(()),
            tier_gate: tokio::sync::Mutex::new(()),
            tier_failures: AtomicU64::new(0),
            history_first_order: AtomicBool::new(false),
            stocks_delayed: AtomicBool::new(false),
            stock_ranges: Mutex::new(BTreeMap::new()),
            eod: Mutex::new(BTreeMap::new()),
            open_interest: Mutex::new(HashMap::new()),
        }
    }

    #[must_use]
    pub fn config(&self) -> &ThetaDataConfig {
        &self.config
    }

    /// Last known status, **without any I/O**.
    #[must_use]
    pub fn status(&self) -> Arc<ThetaDataStatus> {
        self.status.load_full()
    }

    pub(crate) fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// The option roots of `underlying`: `[SPX, SPXW]`, or one root for an
    /// underlying that lists everything on its own (`[XSP]`, `[AAPL]`).
    pub(crate) fn underlying_roots(underlying: &str) -> Vec<String> {
        let mut roots = vec![underlying.to_string(), weekly_root(underlying)];
        roots.dedup();
        roots
    }

    /// The contract a `{contract, …}` entry names, for an underlying whose
    /// root table knows the entry's symbol (settlement from the root, never
    /// the calendar).
    #[allow(dead_code)] // the history half's
    pub(crate) fn contract_of(underlying: &str, key: &wire::ContractKey) -> Option<OptionContract> {
        let settlement = settlement_for_root(underlying, &key.symbol)?;
        Some(OptionContract {
            underlying: underlying.to_string(),
            root: key.symbol.clone(),
            expiry: key.expiration,
            settlement,
            strike: key.strike.normalize(),
            right: key.right,
            multiplier: 100,
        })
    }

    /// The history cache (`history.rs`).
    #[allow(dead_code)] // the history half of the provider is its user
    pub(crate) fn history_cache(&self) -> MutexGuard<'_, HistoryCache> {
        lock(&self.history_cache)
    }

    // ------------------------------------------------------------ status

    fn update_status(&self, edit: impl FnOnce(&mut ThetaDataStatus)) {
        let _guard = lock(&self.status_edit);
        let mut next = (*self.status.load_full()).clone();
        edit(&mut next);
        self.status.store(Arc::new(next));
    }

    fn is_not_running(err: &MarketDataError) -> bool {
        matches!(err, MarketDataError::Transport { detail, .. } if detail.starts_with(NOT_RUNNING))
    }

    /// A spot attempt finished.
    pub(crate) fn record_spot(&self, outcome: std::result::Result<(), &MarketDataError>) {
        let now = self.clock.now();
        self.update_status(|s| match outcome {
            Ok(()) => {
                s.spot_error = None;
                s.unreachable = false;
                s.last_success = Some(now);
            }
            Err(err) => {
                s.spot_error = Some(err.to_string());
                s.unreachable = Self::is_not_running(err);
            }
        });
    }

    /// Whether the spot just served is the delayed one (`Some` sentence).
    pub(crate) fn record_delayed_spot(&self, sentence: Option<String>) {
        self.update_status(|s| s.delayed_spot = sentence);
    }

    /// An options attempt (quotes, listing, chain, history) finished.
    pub(crate) fn record_options(&self, outcome: std::result::Result<(), &MarketDataError>) {
        if crate::unrecorded::is_on() {
            return;
        }
        let now = self.clock.now();
        self.update_status(|s| match outcome {
            Ok(()) => {
                s.options_error = None;
                s.unreachable = false;
                s.last_success = Some(now);
            }
            Err(err) => {
                s.options_error = Some(err.to_string());
                s.unreachable = Self::is_not_running(err);
            }
        });
    }

    /// The sticky greeks tier learnt so far.
    pub(crate) fn greeks_tier(&self) -> Option<GreeksTier> {
        self.status.load().greeks_tier
    }

    /// Record what a greeks request taught us: the tier (when it learnt
    /// one) and the outcome — `None` clears the greeks error, `Some` sets it.
    pub(crate) fn record_greeks(&self, tier: Option<GreeksTier>, error: Option<String>) {
        self.update_status(|s| {
            if let Some(tier) = tier {
                s.greeks_tier = Some(tier);
            }
            s.greeks_error = error;
        });
    }

    // ------------------------------------------------------ request core

    fn timeout_for(&self, endpoint: Endpoint) -> Duration {
        if endpoint.is_history() {
            self.config.history_timeout
        } else {
            self.config.snapshot_timeout
        }
    }

    /// The one URL builder: base URL, a closed-set path, the query, and
    /// `format=json` last (the terminal's default is CSV).
    fn url(&self, endpoint: Endpoint, query: &Query) -> String {
        let base = &self.config.base_url;
        let path = endpoint.path();
        if endpoint == Endpoint::MddsStatus {
            return format!("{base}{path}");
        }
        let query = query.encode();
        if query.is_empty() {
            format!("{base}{path}?format=json")
        } else {
            format!("{base}{path}?{query}&format=json")
        }
    }

    /// The query string exactly as it is sent (`format=json` included) —
    /// what `thetadata-check` prints.
    pub(crate) fn sent_query(endpoint: Endpoint, query: &Query) -> String {
        if endpoint == Endpoint::MddsStatus {
            return String::new();
        }
        let query = query.encode();
        if query.is_empty() {
            "format=json".to_string()
        } else {
            format!("{query}&format=json")
        }
    }

    fn transport_error(&self, err: reqwest::Error, timeout: Duration) -> MarketDataError {
        if err.is_connect() {
            return MarketDataError::Transport {
                provider: THETADATA,
                detail: format!("{NOT_RUNNING}{}", self.config.base_url),
            };
        }
        if err.is_timeout() {
            return MarketDataError::Timeout {
                provider: THETADATA,
                timeout,
            };
        }
        MarketDataError::Transport {
            provider: THETADATA,
            detail: err.without_url().to_string(),
        }
    }

    /// One GET, under the semaphore, retrying 429 and 571 only (the permit
    /// is released while the backoff sleeps). Transport errors are mapped;
    /// every HTTP status comes back as an [`Exchange`].
    async fn exchange(
        &self,
        endpoint: Endpoint,
        query: &Query,
        timeout: Duration,
    ) -> Result<Exchange> {
        let url = self.url(endpoint, query);
        let Some(http) = self.http.as_ref() else {
            return Err(MarketDataError::Transport {
                provider: THETADATA,
                detail: "Wingspan could not set up its HTTP client for the Theta Terminal"
                    .to_string(),
            });
        };
        let mut attempts = 0u32;
        loop {
            attempts += 1;
            let permit = self.semaphore.acquire().await.ok();
            let response = http
                .get(&url)
                .timeout(timeout)
                .send()
                .await
                .map_err(|e| self.transport_error(e, timeout))?;
            let status = response.status().as_u16();
            if matches!(status, 429 | 571) && attempts <= self.config.max_retries {
                let wait = retry_after(response.headers()).unwrap_or_else(|| {
                    backoff(attempts, self.config.backoff_base, self.config.backoff_max)
                });
                drop(response);
                drop(permit);
                tracing::debug!(
                    ?wait,
                    attempt = attempts,
                    status,
                    endpoint = endpoint.path(),
                    "thetadata backing off"
                );
                tokio::time::sleep(wait).await;
                continue;
            }
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let body = response
                .text()
                .await
                .map_err(|e| self.transport_error(e, timeout))?;
            drop(permit);
            return Ok(Exchange {
                status,
                content_type,
                body,
                attempts,
            });
        }
    }

    /// The sentence for a non-2xx answer (472 is not an error and never
    /// reaches here from the row readers).
    pub(crate) fn status_error(
        &self,
        endpoint: Endpoint,
        status: u16,
        body: &str,
        attempts: u32,
    ) -> MarketDataError {
        let body = truncate(body, 200);
        let detail = match status {
            429 => {
                return MarketDataError::RateLimited {
                    provider: THETADATA,
                    attempts,
                }
            }
            300..=399 => format!(
                "{} answered with a redirect, which Wingspan does not follow — [thetadata] \
                 base_url must be the Theta Terminal's own address",
                self.config.base_url
            ),
            404 => format!(
                "the Theta Terminal does not know {} — update the Theta Terminal",
                endpoint.path()
            ),
            410 => "that is a v2 Theta Terminal; Wingspan needs v3".to_string(),
            470 => format!("the Theta Terminal reported a general error: {body}"),
            403 | 471 => format!(
                "your Theta Data subscription does not include {}",
                endpoint.subscription_need()
            ),
            473 => format!("the Theta Terminal refused the request's parameters: {body}"),
            474 => "Theta Terminal has lost its connection to Theta Data".to_string(),
            475 => format!("the Theta Terminal could not parse the request: {body}"),
            476 => "the Theta Terminal saw this machine switch between 127.0.0.1 and localhost \
                    — use one spelling in [thetadata] base_url and restart the terminal"
                .to_string(),
            478 => "more than one Theta Terminal is running with your login — close the others"
                .to_string(),
            570 => "the request was too large for the Theta Terminal".to_string(),
            571 => "the Theta Terminal is still starting up — try again in a minute".to_string(),
            572 => format!("the Theta Terminal hit an internal error: {body}"),
            _ => body,
        };
        MarketDataError::Http {
            provider: THETADATA,
            status,
            detail,
        }
    }

    fn decode_error(endpoint: Endpoint, exchange: &Exchange) -> MarketDataError {
        let head: String = exchange.body.trim().chars().take(80).collect();
        MarketDataError::Decode {
            provider: THETADATA,
            detail: format!(
                "expected JSON from {}, got {}: {head}",
                endpoint.path(),
                exchange
                    .content_type
                    .as_deref()
                    .unwrap_or("no content type")
            ),
        }
    }

    /// The `response` array of an answer: 2xx JSON → its rows; 472 → none;
    /// anything else → the mapped error.
    fn json_answer(&self, endpoint: Endpoint, exchange: &Exchange) -> Result<Vec<Value>> {
        match exchange.status {
            200..=299 => wire::response_array(&exchange.body)
                .ok_or_else(|| Self::decode_error(endpoint, exchange)),
            472 => Ok(Vec::new()),
            status => Err(self.status_error(endpoint, status, &exchange.body, exchange.attempts)),
        }
    }

    async fn values_within(
        &self,
        endpoint: Endpoint,
        query: &Query,
        timeout: Duration,
    ) -> Result<Vec<Value>> {
        let exchange = self.exchange(endpoint, query, timeout).await?;
        self.json_answer(endpoint, &exchange)
    }

    fn none_readable(endpoint: Endpoint, n: usize) -> MarketDataError {
        MarketDataError::Decode {
            provider: THETADATA,
            detail: format!(
                "none of the {n} rows from {} could be read",
                endpoint.path()
            ),
        }
    }

    async fn rows_within<T: DeserializeOwned>(
        &self,
        endpoint: Endpoint,
        query: Query,
        timeout: Duration,
    ) -> Result<Vec<T>> {
        let values = self.values_within(endpoint, &query, timeout).await?;
        let rows: Vec<T> = wire::flat_rows(&values);
        if rows.is_empty() && !values.is_empty() {
            return Err(Self::none_readable(endpoint, values.len()));
        }
        Ok(rows)
    }

    async fn contract_rows_within<T: DeserializeOwned>(
        &self,
        endpoint: Endpoint,
        query: Query,
        timeout: Duration,
    ) -> Result<Vec<wire::ContractRows<T>>> {
        let values = self.values_within(endpoint, &query, timeout).await?;
        let rows: Vec<wire::ContractRows<T>> = wire::contract_rows(&values);
        if rows.is_empty() && !values.is_empty() {
            return Err(Self::none_readable(endpoint, values.len()));
        }
        Ok(rows)
    }

    /// Flat JSON rows (index, list endpoints). 472 / an empty `response` →
    /// `Ok(vec![])`; unreadable rows are skipped, and if every row is
    /// unreadable that is a `Decode` error.
    pub(crate) async fn rows<T: DeserializeOwned>(
        &self,
        endpoint: Endpoint,
        query: Query,
    ) -> Result<Vec<T>> {
        self.rows_within(endpoint, query, self.timeout_for(endpoint))
            .await
    }

    /// `{contract, data}` entries (option snapshot / at-time / history
    /// endpoints), with the same rules as [`ThetaData::rows`].
    pub(crate) async fn contract_rows<T: DeserializeOwned>(
        &self,
        endpoint: Endpoint,
        query: Query,
    ) -> Result<Vec<wire::ContractRows<T>>> {
        self.contract_rows_within(endpoint, query, self.timeout_for(endpoint))
            .await
    }

    /// For the self-check: one request (429/571 retried like any other),
    /// nothing recorded into the status or the greeks tier.
    pub(crate) async fn raw(&self, endpoint: Endpoint, query: Query) -> RawAnswer {
        let started = Instant::now();
        match self
            .exchange(endpoint, &query, self.timeout_for(endpoint))
            .await
        {
            Err(err) => RawAnswer {
                status: None,
                elapsed: started.elapsed(),
                content_type: None,
                rows: Err(err),
                text: None,
            },
            Ok(exchange) => {
                let success = (200..300).contains(&exchange.status);
                let rows = if endpoint == Endpoint::MddsStatus {
                    if success {
                        Ok(Vec::new())
                    } else {
                        Err(self.status_error(
                            endpoint,
                            exchange.status,
                            &exchange.body,
                            exchange.attempts,
                        ))
                    }
                } else {
                    self.json_answer(endpoint, &exchange)
                };
                let text =
                    (endpoint == Endpoint::MddsStatus || !success).then(|| exchange.body.clone());
                RawAnswer {
                    status: Some(exchange.status),
                    elapsed: started.elapsed(),
                    content_type: exchange.content_type,
                    rows,
                    text,
                }
            }
        }
    }

    // ------------------------------------------------------------- probe

    /// Explicit I/O, for Diagnostics / `doctor --probe` only: is the
    /// terminal there, is it connected to Theta Data, and (with
    /// `subscriptions`) does the subscription cover the real-time index and
    /// the greeks. Every request is capped at [`PROBE_TIMEOUT`]. Never
    /// changes the sticky greeks tier or the status.
    pub async fn probe(&self, subscriptions: bool) -> ThetaDataProbe {
        let base_url = self.config.base_url.clone();
        let mdds = self
            .exchange(Endpoint::MddsStatus, &Query::new(), PROBE_TIMEOUT)
            .await;
        let (reachable, mdds, terminal) = match mdds {
            Err(err) => (false, None, err.to_string()),
            Ok(exchange) if (200..300).contains(&exchange.status) => {
                let status = MddsStatus::parse(&exchange.body);
                let sentence = status.sentence();
                (true, Some(status), sentence)
            }
            Ok(exchange) => {
                let err = self.status_error(
                    Endpoint::MddsStatus,
                    exchange.status,
                    &exchange.body,
                    exchange.attempts,
                );
                let sentence = match &err {
                    MarketDataError::Http {
                        status: 410,
                        detail,
                        ..
                    } => detail.clone(),
                    other => other.to_string(),
                };
                (true, None, sentence)
            }
        };
        let mut probe = ThetaDataProbe {
            base_url,
            reachable,
            mdds,
            terminal,
            index: None,
            greeks: None,
        };
        if !(subscriptions && reachable) {
            return probe;
        }
        let (index, spot) = self.probe_index().await;
        probe.index = Some(index);
        probe.greeks = Some(self.probe_greeks(spot).await);
        probe
    }

    fn check_sentence(err: &MarketDataError) -> String {
        match err {
            MarketDataError::Http { detail, .. } => detail.clone(),
            other => other.to_string(),
        }
    }

    async fn probe_index(&self) -> (SubscriptionCheck, Option<Decimal>) {
        let answer: Result<Vec<wire::PriceRow>> = self
            .rows_within(
                Endpoint::IndexSnapshotPrice,
                Query::new().symbol("SPX"),
                PROBE_TIMEOUT,
            )
            .await;
        match answer {
            Ok(rows) => match rows
                .iter()
                .find(|r| r.price.is_some_and(|p| p > Decimal::ZERO))
            {
                Some(row) => {
                    let price = row.price.unwrap_or_default();
                    let at = row.timestamp.map_or_else(
                        || "an unknown time".to_string(),
                        |t| format!("{} New York time", t.format("%H:%M:%S")),
                    );
                    (
                        SubscriptionCheck {
                            ok: true,
                            detail: format!("real-time SPX index data: SPX {price} at {at}"),
                        },
                        Some(price),
                    )
                }
                None => (
                    SubscriptionCheck {
                        ok: false,
                        detail: "the terminal returned no SPX index price".to_string(),
                    },
                    None,
                ),
            },
            Err(err) => {
                let detail = if refused(&err) {
                    format!(
                        "{} — spot comes from the next rung",
                        Self::check_sentence(&err)
                    )
                } else {
                    Self::check_sentence(&err)
                };
                (SubscriptionCheck { ok: false, detail }, None)
            }
        }
    }

    /// Which greeks endpoint the subscription allows, asked of ONE contract:
    /// the call at the strike nearest SPX on the first SPXW expiration
    /// *after* today (today's 0DTE drops out of the snapshots once its
    /// session ends — RESEARCH §5 — and an evening check would then ask a
    /// contract that has no data). Only a non-empty 2xx proves an endpoint
    /// is in the subscription and only a refusal (403, or the documented
    /// 471) proves it is not: a 472 or an
    /// empty answer proves nothing, so it never counts as a pass.
    async fn probe_greeks(&self, spot: Option<Decimal>) -> SubscriptionCheck {
        let not_ok = |detail: String| SubscriptionCheck { ok: false, detail };
        let Some(spot) = spot else {
            return not_ok("not checked: no SPX level to pick a strike".to_string());
        };
        let today = wingspan_core::calendar::market_date(self.clock.now());
        let root = weekly_root("SPX");
        let listed: Result<Vec<wire::ExpirationRow>> = self
            .rows_within(
                Endpoint::OptionListExpirations,
                Query::new().symbol(&root),
                PROBE_TIMEOUT,
            )
            .await;
        let expiry = match listed {
            Ok(rows) => rows
                .iter()
                .map(|r| r.expiration)
                .filter(|e| *e > today)
                .min(),
            Err(err) => return not_ok(format!("not checked: {}", Self::check_sentence(&err))),
        };
        let Some(expiry) = expiry else {
            return not_ok("not checked: no SPXW expiration after today is listed".to_string());
        };
        let step = Decimal::from(25);
        let strike = ((spot / step).round() * step).normalize();
        let query = || {
            Query::new()
                .symbol(&root)
                .expiration(expiry)
                .strike(strike)
                .right(Right::Call)
        };
        let all = self
            .probe_greeks_endpoint(Endpoint::OptionSnapshotGreeksAll, query())
            .await;
        if let GreeksProbe::Error(err) = &all {
            return not_ok(Self::check_sentence(err));
        }
        if matches!(all, GreeksProbe::Granted) {
            return SubscriptionCheck {
                ok: true,
                detail: "Options Pro: delta, gamma, theta and vega from Theta Data".to_string(),
            };
        }
        let first = self
            .probe_greeks_endpoint(Endpoint::OptionSnapshotGreeksFirstOrder, query())
            .await;
        let contract = format!("SPXW {expiry} {strike} call");
        match (all, first) {
            (_, GreeksProbe::Error(err)) => not_ok(Self::check_sentence(&err)),
            (GreeksProbe::Refused, GreeksProbe::Granted) => SubscriptionCheck {
                ok: true,
                detail: "Options Standard: delta, theta and vega from Theta Data (gamma is \
                         computed by Wingspan)"
                    .to_string(),
            },
            (_, GreeksProbe::Granted) => SubscriptionCheck {
                ok: true,
                detail: format!(
                    "Options Standard or better: delta, theta and vega from Theta Data (whether \
                     gamma is too could not be told: /greeks/all had no data for {contract})"
                ),
            },
            (_, GreeksProbe::Refused) => not_ok(
                "your Theta Data subscription does not include option greeks — every greek \
                 is computed by Wingspan"
                    .to_string(),
            ),
            (_, GreeksProbe::NoData) => not_ok(format!(
                "not checked: Theta Data had no greeks for {contract} (outside market hours \
                 the vendor may have none) — run the checks again during the session"
            )),
        }
    }

    /// One single-contract greeks request of the probe, graded.
    async fn probe_greeks_endpoint(&self, endpoint: Endpoint, query: Query) -> GreeksProbe {
        match self.exchange(endpoint, &query, PROBE_TIMEOUT).await {
            Err(err) => GreeksProbe::Error(err),
            Ok(ex) if is_tier_refusal(ex.status) => GreeksProbe::Refused,
            Ok(ex) => match self.json_answer(endpoint, &ex) {
                Ok(rows) if rows.is_empty() => GreeksProbe::NoData,
                Ok(_) => GreeksProbe::Granted,
                Err(err) => GreeksProbe::Error(err),
            },
        }
    }
}

/// What one probe greeks request proved.
enum GreeksProbe {
    /// A 2xx with rows: the endpoint is in the subscription.
    Granted,
    /// 403 or 471: it is not.
    Refused,
    /// 472 or an empty answer: nothing either way.
    NoData,
    /// Any other answer, with its sentence (naming the endpoint asked).
    Error(MarketDataError),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn greeks_mode_has_exactly_two_spellings() {
        assert_eq!("computed".parse::<GreeksMode>(), Ok(GreeksMode::Computed));
        assert_eq!(
            " thetadata ".parse::<GreeksMode>(),
            Ok(GreeksMode::ThetaData)
        );
        assert!("ThetaData".parse::<GreeksMode>().is_err());
        assert!("theta".parse::<GreeksMode>().is_err());
        assert_eq!(GreeksMode::default(), GreeksMode::Computed);
        assert_eq!(GreeksMode::ThetaData.to_string(), "thetadata");
        assert_eq!(
            serde_json::to_string(&GreeksMode::ThetaData).unwrap(),
            "\"thetadata\""
        );
        assert_eq!(
            serde_json::from_str::<GreeksMode>("\"computed\"").unwrap(),
            GreeksMode::Computed
        );
        assert!(serde_json::from_str::<GreeksMode>("\"both\"").is_err());
        assert_eq!(GreeksTier::FirstOrder.as_str(), "first_order");
        assert_eq!(
            serde_json::to_string(&GreeksTier::FirstOrder).unwrap(),
            "\"first_order\""
        );
    }

    #[test]
    fn mdds_status_parses_leniently() {
        assert_eq!(MddsStatus::parse(" CONNECTED\n"), MddsStatus::Connected);
        assert_eq!(MddsStatus::parse("unverified"), MddsStatus::Unverified);
        assert_eq!(MddsStatus::parse("DISCONNECTED"), MddsStatus::Disconnected);
        assert_eq!(MddsStatus::parse("ERROR"), MddsStatus::Error);
        assert_eq!(
            MddsStatus::parse(" WARMING UP "),
            MddsStatus::Other("WARMING UP".into())
        );
        assert_eq!(MddsStatus::parse("WARMING UP").as_wire(), "WARMING UP");
        assert_eq!(MddsStatus::Connected.as_wire(), "CONNECTED");
    }

    #[test]
    fn the_config_normalizes_and_floors() {
        let config = ThetaDataConfig::new("http://localhost:25503/").unwrap();
        assert_eq!(config.base_url, "http://localhost:25503/v3");
        assert_eq!(config.greeks, GreeksMode::Computed);
        assert_eq!(config.max_in_flight, DEFAULT_MAX_IN_FLIGHT);
        assert_eq!(
            ThetaDataConfig::new("ftp://x").unwrap_err(),
            "it must start with http:// or https://"
        );
        let config = ThetaDataConfig::default()
            .with_base_url("http://127.0.0.1:9/")
            .with_max_in_flight(0)
            .with_greeks(GreeksMode::ThetaData);
        assert_eq!(config.base_url, "http://127.0.0.1:9/v3");
        assert_eq!(config.max_in_flight, 1);
        assert_eq!(config.greeks, GreeksMode::ThetaData);
        assert_eq!(ThetaDataConfig::default().base_url, DEFAULT_BASE_URL);
    }

    #[test]
    fn health_reports_unreachable_then_options_then_spot_then_greeks() {
        let mut status =
            ThetaDataStatus::empty(&ThetaDataConfig::default().with_greeks(GreeksMode::ThetaData));
        assert_eq!(status.health(), Health::Ready);
        status.greeks_error = Some("thetadata did not answer within 10s".into());
        assert_eq!(
            status.health(),
            Health::Degraded(
                "greeks are computed by Wingspan: thetadata did not answer within 10s".into()
            )
        );
        status.spot_error = Some("spot".into());
        assert_eq!(status.health(), Health::Degraded("spot".into()));
        status.options_error = Some("options".into());
        assert_eq!(status.health(), Health::Degraded("options".into()));
        status.unreachable = true;
        assert_eq!(status.health(), Health::Unavailable("spot".into()));
        // A delayed stock price is said beside whatever else is wrong, and
        // is no reason at all for the archive.
        let mut delayed = ThetaDataStatus::empty(&ThetaDataConfig::default());
        delayed.delayed_spot = Some("late".into());
        assert_eq!(delayed.health(), Health::Degraded("late".into()));
        assert_eq!(delayed.history_health(), Health::Ready);
        delayed.options_error = Some("options".into());
        assert_eq!(delayed.health(), Health::Degraded("options; late".into()));
        assert_eq!(delayed.history_health(), Health::Degraded("options".into()));
        // A greeks error says nothing in computed mode (none is ever asked).
        let mut computed = ThetaDataStatus::empty(&ThetaDataConfig::default());
        computed.greeks_error = Some("x".into());
        assert_eq!(computed.health(), Health::Ready);
    }

    #[test]
    fn every_status_has_its_sentence() {
        let client = ThetaData::new(ThetaDataConfig::default());
        let sentence = |status: u16| {
            client
                .status_error(Endpoint::OptionSnapshotQuote, status, "  BODY TEXT ", 4)
                .to_string()
        };
        assert_eq!(
            sentence(404),
            "thetadata returned HTTP 404: the Theta Terminal does not know \
             /option/snapshot/quote — update the Theta Terminal"
        );
        assert_eq!(
            sentence(410),
            "thetadata returned HTTP 410: that is a v2 Theta Terminal; Wingspan needs v3"
        );
        assert_eq!(
            sentence(429),
            "thetadata rate-limited us; gave up after 4 attempt(s)"
        );
        assert!(sentence(470).ends_with("general error: BODY TEXT"));
        assert_eq!(
            sentence(471),
            "thetadata returned HTTP 471: your Theta Data subscription does not include \
             option quotes (Options Value or better)"
        );
        // What a real terminal sends for the same thing.
        assert_eq!(
            sentence(403),
            "thetadata returned HTTP 403: your Theta Data subscription does not include \
             option quotes (Options Value or better)"
        );
        assert!(is_tier_refusal(403) && is_tier_refusal(471));
        assert!(!is_tier_refusal(472) && !is_tier_refusal(401) && !is_tier_refusal(404));
        assert!(sentence(473).ends_with("refused the request's parameters: BODY TEXT"));
        assert!(sentence(474).ends_with("Theta Terminal has lost its connection to Theta Data"));
        assert!(sentence(475).ends_with("could not parse the request: BODY TEXT"));
        assert!(sentence(476).contains("127.0.0.1 and localhost"));
        assert!(sentence(478).ends_with(
            "more than one Theta Terminal is running with your login — close the others"
        ));
        assert!(sentence(570).ends_with("the request was too large for the Theta Terminal"));
        assert!(sentence(571).ends_with("still starting up — try again in a minute"));
        assert!(sentence(572).ends_with("hit an internal error: BODY TEXT"));
        assert_eq!(sentence(599), "thetadata returned HTTP 599: BODY TEXT");
        let long = "x".repeat(500);
        let err = client.status_error(Endpoint::OptionSnapshotQuote, 470, &long, 1);
        assert!(err.to_string().len() < 300, "{err}");
    }

    #[test]
    fn urls_are_built_from_the_closed_set_with_format_json_last() {
        let client = ThetaData::new(ThetaDataConfig::default());
        assert_eq!(
            client.url(Endpoint::IndexSnapshotPrice, &Query::new().symbol("SPX")),
            "http://127.0.0.1:25503/v3/index/snapshot/price?symbol=SPX&format=json"
        );
        assert_eq!(
            client.url(Endpoint::MddsStatus, &Query::new().symbol("SPX")),
            "http://127.0.0.1:25503/v3/terminal/mdds/status"
        );
        assert_eq!(
            ThetaData::sent_query(Endpoint::OptionListExpirations, &Query::new()),
            "format=json"
        );
    }

    #[test]
    fn the_history_cache_is_a_bounded_lru() {
        let day = NaiveDate::from_ymd_opt(2026, 8, 28).unwrap();
        let key = |n: u32| -> HistoryKey {
            (
                Endpoint::OptionAtTimeQuote,
                "SPXW".into(),
                Some(day),
                None,
                day,
                NaiveTime::from_hms_opt(10, n, 0).unwrap(),
            )
        };
        let mut cache = HistoryCache::new(2, 1_000);
        assert!(cache.is_empty());
        cache.put(key(0), Arc::new(vec![1u32]), 1);
        cache.put(key(1), Arc::new(vec![2u32]), 1);
        // Touch 0, so 1 is the least recently used.
        assert_eq!(cache.get::<Vec<u32>>(&key(0)).as_deref(), Some(&vec![1]));
        cache.put(key(2), Arc::new(vec![3u32]), 1);
        assert_eq!(cache.len(), 2);
        assert!(cache.get::<Vec<u32>>(&key(1)).is_none());
        assert!(cache.get::<Vec<u32>>(&key(2)).is_some());
        // The wrong type is a miss, not a panic.
        assert!(cache.get::<String>(&key(0)).is_none());
        let mut none = HistoryCache::new(0, 1_000);
        none.put(key(0), Arc::new(1u8), 1);
        assert!(none.is_empty());
    }

    #[test]
    fn the_history_cache_is_bounded_by_rows_too() {
        let day = NaiveDate::from_ymd_opt(2026, 8, 28).unwrap();
        let key = |n: u32| -> HistoryKey {
            (
                Endpoint::OptionAtTimeQuote,
                "SPXW".into(),
                Some(day),
                None,
                day,
                NaiveTime::from_hms_opt(10, n, 0).unwrap(),
            )
        };
        // Room for 100 entries but only 3,000 rows: whole expiries of 1,500
        // contracts each fit two at a time, however many entries are free.
        let mut cache = HistoryCache::new(100, 3_000);
        cache.put(key(0), Arc::new(0u8), 1_500);
        cache.put(key(1), Arc::new(1u8), 1_500);
        assert_eq!((cache.len(), cache.rows()), (2, 3_000));
        cache.put(key(2), Arc::new(2u8), 1_500);
        assert_eq!((cache.len(), cache.rows()), (2, 3_000));
        assert!(cache.get::<u8>(&key(0)).is_none(), "the oldest went");
        // Small entries pack in beside them until the rows run out.
        cache.put(key(3), Arc::new(3u8), 10);
        assert_eq!(cache.len(), 2, "one big entry made room for it");
        assert_eq!(cache.rows(), 1_510);
        // Replacing a key counts its rows once.
        cache.put(key(3), Arc::new(4u8), 20);
        assert_eq!(cache.rows(), 1_520);
        // A value larger than the whole budget is not kept at all.
        cache.put(key(9), Arc::new(9u8), 3_001);
        assert!(cache.get::<u8>(&key(9)).is_none());
        assert_eq!(cache.rows(), 1_520);
    }
}
