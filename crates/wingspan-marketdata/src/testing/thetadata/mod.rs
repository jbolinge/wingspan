//! A fake Theta Terminal: the documented v3 endpoints, in the documented
//! wire format, for any symbol, expiry and instant — so every test (and the
//! devserver's `fake-thetadata` subcommand) can run the real client against
//! something that answers like the terminal, without one.
//!
//! **A wrong fake makes every later test lie**, so it is built from the
//! vendor's OpenAPI spec and its sample responses:
//!
//! * the JSON envelope `{"response":[…]}` — flat rows for the index and list
//!   endpoints, `{"contract":{…},"data":[…]}` entries for the option ones;
//! * keys in a **shuffled-but-fixed** order (never alphabetical), plus one
//!   unknown key per row (`"ext": 0`), so a parser that relies on order or
//!   refuses unknown keys fails here first;
//! * numbers as the vendor prints them: prices with two decimals (`1.50`),
//!   strikes with three (`275.000`), sizes as integers; greeks at full `f64`
//!   precision (the vendor prints four decimals — the client's parser is
//!   tested on those samples separately — and full precision lets a round
//!   trip through the unit conversion be exact);
//! * timestamps as New York wall time with milliseconds and no zone
//!   (`2026-08-31T12:00:00.000`);
//! * CSV when `format` is absent or `csv` (the terminal's default — a client
//!   that forgets `format=json` decodes garbage here);
//! * the status codes of the vendor's error table with plain-text bodies:
//!   472 for no data, 474 while MDDS is not connected, 473 for a malformed
//!   parameter, 410 for a `/v2` path, 404 for anything else;
//! * **403 for a tier the configured subscription lacks**, with the
//!   sentence a real terminal sends (seen 2026-12-14: `Requesting an option
//!   endpoint requiring a professional subscription, but you only have a
//!   STANDARD subscription. …`, content type `application/json` although the
//!   body is a sentence) — not the 471 of the vendor's documentation. An
//!   option history request for a date before the tier's first one is a 403
//!   too (`Requesting options history requiring a PROFESSIONAL
//!   subscription, …`); an index one is a plain 472. `/v3/terminal/shutdown` answers like
//!   the real one (it would kill it) and is logged with no endpoint, so a
//!   test can prove the client never asks for it.
//!
//! The option roots it serves are those of SPX, XSP and two stocks, ACME and
//! AAPL (one surface under two names: the self-check asks for AAPL by name).
//! On a stock snapshot `venue=nqb` is real time and refused on Stocks Value
//! with HTTP 400 and a real terminal's sentence (seen 2026-12-22), or — with
//! [`FakeTerminalConfig::delayed_nqb`] — answered 15 minutes late; `venue=utp_cta` is
//! always 15 minutes late. Outside the session a stock's quote is absurdly
//! wide, as the vendor's own sample is.
//!
//! Every price is synthesized from a [`FixtureSource`] (see
//! [`FakeThetaTerminal::fixture`]), so a test computes its expectation from
//! the same surface: `fixture.quote_at_spot(c, fixture.history_spot(T), T)`.

// The request handlers return `Result<_, ResponseTemplate>` so a bad
// parameter is a `?` away from its 473 answer. A `ResponseTemplate` is large,
// but this is test-only code answering one fake request at a time, and boxing
// every early return would only obscure the handlers.
#![allow(clippy::result_large_err)]

mod history;

use std::collections::{BTreeSet, HashMap};
use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, NaiveDate, NaiveTime, Utc, Weekday};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};
use wingspan_core::calendar::{
    close_instant, is_trading_day, market_date, open_instant, previous_trading_day,
};
use wingspan_core::contract::{
    is_index, settlement_for_root, underlying_of_root, OptionContract, Right, Settlement,
};
use wingspan_core::market::OptionQuote;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use crate::clock::{Clock, FixedClock};
use crate::fixture::{FixtureConfig, FixtureSource};
use crate::thetadata::{Endpoint, MddsStatus};

/// Monday 2026-08-31 12:00 New York — the demo present, a trading day.
pub const FAKE_NOW: &str = "2026-08-31T16:00:00Z";

/// [`FAKE_NOW`] as an instant.
#[must_use]
pub fn fake_now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(FAKE_NOW)
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or_default()
}

/// The Options subscription the fake pretends to have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum OptionsTier {
    Value,
    #[default]
    Standard,
    Pro,
}

impl OptionsTier {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            OptionsTier::Value => "value",
            OptionsTier::Standard => "standard",
            OptionsTier::Pro => "pro",
        }
    }
}

impl FromStr for OptionsTier {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "value" => Ok(OptionsTier::Value),
            "standard" => Ok(OptionsTier::Standard),
            "pro" => Ok(OptionsTier::Pro),
            other => Err(format!(
                "{other:?} is not an options tier (value, standard or pro)"
            )),
        }
    }
}

/// The Indices subscription the fake pretends to have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum IndicesTier {
    None,
    Value,
    #[default]
    Standard,
    Pro,
}

impl IndicesTier {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            IndicesTier::None => "none",
            IndicesTier::Value => "value",
            IndicesTier::Standard => "standard",
            IndicesTier::Pro => "pro",
        }
    }
}

impl FromStr for IndicesTier {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "none" => Ok(IndicesTier::None),
            "value" => Ok(IndicesTier::Value),
            "standard" => Ok(IndicesTier::Standard),
            "pro" => Ok(IndicesTier::Pro),
            other => Err(format!(
                "{other:?} is not an indices tier (none, value, standard or pro)"
            )),
        }
    }
}

/// The Stocks subscription the fake pretends to have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum StocksTier {
    /// End-of-day reports only.
    Free,
    #[default]
    Value,
    Standard,
    Pro,
}

impl StocksTier {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            StocksTier::Free => "free",
            StocksTier::Value => "value",
            StocksTier::Standard => "standard",
            StocksTier::Pro => "pro",
        }
    }
}

impl FromStr for StocksTier {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "free" => Ok(StocksTier::Free),
            "value" => Ok(StocksTier::Value),
            "standard" => Ok(StocksTier::Standard),
            "pro" => Ok(StocksTier::Pro),
            other => Err(format!(
                "{other:?} is not a stocks tier (free, value, standard or pro)"
            )),
        }
    }
}

/// An injected failure.
#[derive(Debug, Clone)]
pub enum Failure {
    /// This status, body `"ERROR"` (text/plain).
    Status(u16),
    StatusBody(u16, String),
    /// Any status, content type and body (e.g. 200 text/html).
    Body {
        status: u16,
        content_type: String,
        body: String,
    },
    /// 200 `{"response":[]}`.
    EmptyResponse,
    /// The normal answer, after this delay (timeouts).
    Delay(Duration),
}

/// How the fake starts.
#[derive(Debug, Clone)]
pub struct FakeTerminalConfig {
    pub fixture: FixtureConfig,
    pub clock: Arc<dyn Clock>,
    /// Where the synthetic history meets the live fixture; `None` =
    /// `clock.now()` at start.
    pub history_anchor: Option<DateTime<Utc>>,
    pub options_tier: OptionsTier,
    pub indices_tier: IndicesTier,
    pub stocks_tier: StocksTier,
    /// On Stocks Value, answer `venue=nqb` 15 minutes late instead of
    /// refusing it.
    pub delayed_nqb: bool,
    /// Symbols every endpoint refuses with a 403 (`XSP`: the hedge then has
    /// only its SPXW proxy).
    pub refused_symbols: Vec<String>,
    pub mdds: MddsStatus,
    pub latency: Duration,
}

impl Default for FakeTerminalConfig {
    fn default() -> Self {
        Self {
            fixture: FixtureConfig::default(),
            clock: Arc::new(FixedClock(fake_now())),
            history_anchor: None,
            options_tier: OptionsTier::default(),
            indices_tier: IndicesTier::default(),
            stocks_tier: StocksTier::default(),
            delayed_nqb: false,
            refused_symbols: Vec::new(),
            mdds: MddsStatus::Connected,
            latency: Duration::ZERO,
        }
    }
}

/// One request the fake received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoggedRequest {
    /// `None`: not in the closed set (404, 410, the shutdown path…).
    pub endpoint: Option<Endpoint>,
    /// The full path, e.g. `"/v3/option/snapshot/quote"`.
    pub path: String,
    /// Exactly as received, `""` when none.
    pub raw_query: String,
    /// Decoded, in order.
    pub query: Vec<(String, String)>,
    pub at: Instant,
}

/// The log keeps at most this many requests (the devserver runs for hours).
const LOG_CAP: usize = 10_000;

#[derive(Debug)]
struct Inner {
    options_tier: OptionsTier,
    indices_tier: IndicesTier,
    stocks_tier: StocksTier,
    delayed_nqb: bool,
    refused_symbols: BTreeSet<String>,
    mdds: MddsStatus,
    latency: Duration,
    /// The failure and how many more requests it applies to (`None`: until
    /// cleared).
    failures: HashMap<Endpoint, (Failure, Option<u32>)>,
    registered: BTreeSet<OptionContract>,
    /// Every request and the delay it was answered after.
    log: Vec<(LoggedRequest, Duration)>,
}

/// The fake's state, shared by the server's responder and the handle.
#[derive(Debug)]
pub(crate) struct FakeState {
    fixture: FixtureSource,
    clock: Arc<dyn Clock>,
    inner: Mutex<Inner>,
}

/// The query of one request.
#[derive(Debug, Clone)]
pub(crate) struct Params {
    pairs: Vec<(String, String)>,
}

/// The fake terminal. Dropping it stops the server.
pub struct FakeThetaTerminal {
    server: MockServer,
    state: Arc<FakeState>,
}

impl std::fmt::Debug for FakeThetaTerminal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeThetaTerminal")
            .field("uri", &self.server.uri())
            .finish_non_exhaustive()
    }
}

struct Responder(Arc<FakeState>);

impl Respond for Responder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        self.0.handle(request)
    }
}

impl FakeThetaTerminal {
    /// The default configuration on an ephemeral port.
    pub async fn start() -> Self {
        Self::start_with(FakeTerminalConfig::default()).await
    }

    pub async fn start_with(config: FakeTerminalConfig) -> Self {
        Self::serve(MockServer::start().await, config).await
    }

    /// The devserver subcommand: serve on a listener the caller bound.
    pub async fn start_on(listener: std::net::TcpListener, config: FakeTerminalConfig) -> Self {
        let server = MockServer::builder()
            .listener(listener)
            // The fake keeps its own (bounded) log; wiremock's would grow
            // for as long as the devserver runs.
            .disable_request_recording()
            .start()
            .await;
        Self::serve(server, config).await
    }

    async fn serve(server: MockServer, config: FakeTerminalConfig) -> Self {
        let anchor = config.history_anchor.unwrap_or_else(|| config.clock.now());
        let mut fixture = FixtureSource::new(config.fixture);
        for extra in [
            FixtureConfig::xsp(),
            FixtureConfig::acme(),
            FixtureConfig {
                underlying: "AAPL".to_string(),
                ..FixtureConfig::acme()
            },
        ] {
            if fixture.config_of(&extra.underlying).is_none() {
                fixture = fixture.with_symbol(extra);
            }
        }
        let fixture = fixture
            .with_clock(config.clock.clone())
            .with_history_anchor(anchor);
        let state = Arc::new(FakeState {
            fixture,
            clock: config.clock,
            inner: Mutex::new(Inner {
                options_tier: config.options_tier,
                indices_tier: config.indices_tier,
                stocks_tier: config.stocks_tier,
                delayed_nqb: config.delayed_nqb,
                refused_symbols: config
                    .refused_symbols
                    .iter()
                    .map(|s| s.to_ascii_uppercase())
                    .collect(),
                mdds: config.mdds,
                latency: config.latency,
                failures: HashMap::new(),
                registered: BTreeSet::new(),
                log: Vec::new(),
            }),
        });
        Mock::given(wiremock::matchers::any())
            .respond_with(Responder(state.clone()))
            .mount(&server)
            .await;
        Self { server, state }
    }

    /// `"http://127.0.0.1:PORT"`.
    #[must_use]
    pub fn uri(&self) -> String {
        self.server.uri()
    }

    /// `"http://127.0.0.1:PORT/v3"` — what `[thetadata] base_url` points at.
    #[must_use]
    pub fn base_url(&self) -> String {
        format!("{}/v3", self.server.uri())
    }

    /// The exact source every price is synthesized from:
    /// `FixtureSource::new(config.fixture)`, XSP, ACME and AAPL, all on
    /// `config.clock` and the history anchor.
    #[must_use]
    pub fn fixture(&self) -> &FixtureSource {
        &self.state.fixture
    }

    pub fn set_options_tier(&self, tier: OptionsTier) {
        self.state.inner().options_tier = tier;
    }

    pub fn set_indices_tier(&self, tier: IndicesTier) {
        self.state.inner().indices_tier = tier;
    }

    pub fn set_stocks_tier(&self, tier: StocksTier) {
        self.state.inner().stocks_tier = tier;
    }

    /// See [`FakeTerminalConfig::delayed_nqb`].
    pub fn set_delayed_nqb(&self, delayed: bool) {
        self.state.inner().delayed_nqb = delayed;
    }

    /// Refuse (403) every request that names `symbol`, on any endpoint.
    pub fn refuse_symbol(&self, symbol: &str) {
        self.state
            .inner()
            .refused_symbols
            .insert(symbol.to_ascii_uppercase());
    }

    pub fn set_mdds(&self, status: MddsStatus) {
        self.state.inner().mdds = status;
    }

    pub fn set_latency(&self, latency: Duration) {
        self.state.inner().latency = latency;
    }

    /// Every request to `endpoint` fails this way until
    /// [`FakeThetaTerminal::clear_failures`].
    pub fn fail(&self, endpoint: Endpoint, failure: Failure) {
        self.state
            .inner()
            .failures
            .insert(endpoint, (failure, None));
    }

    /// The next `times` requests to `endpoint` fail, then it answers
    /// normally.
    pub fn fail_times(&self, endpoint: Endpoint, failure: Failure, times: u32) {
        self.state
            .inner()
            .failures
            .insert(endpoint, (failure, Some(times)));
    }

    pub fn clear_failures(&self) {
        self.state.inner().failures.clear();
    }

    /// Also serve these contracts' strikes (and list their expirations).
    pub fn list_contracts(&self, contracts: &[OptionContract]) {
        let mut inner = self.state.inner();
        for contract in contracts {
            let mut contract = contract.clone();
            contract.strike = contract.strike.normalize();
            inner.registered.insert(contract);
        }
    }

    /// Every request, in arrival order.
    #[must_use]
    pub fn requests(&self) -> Vec<LoggedRequest> {
        self.state
            .inner()
            .log
            .iter()
            .map(|(r, _)| r.clone())
            .collect()
    }

    #[must_use]
    pub fn requests_to(&self, endpoint: Endpoint) -> Vec<LoggedRequest> {
        self.requests()
            .into_iter()
            .filter(|r| r.endpoint == Some(endpoint))
            .collect()
    }

    pub fn clear_requests(&self) {
        self.state.inner().log.clear();
    }

    /// The most requests whose `[arrival, arrival + delay)` windows overlap.
    /// Meaningful only with a latency of at least 50 ms.
    #[must_use]
    pub fn max_in_flight(&self) -> usize {
        let inner = self.state.inner();
        let windows: Vec<(Instant, Instant)> = inner
            .log
            .iter()
            .map(|(r, delay)| (r.at, r.at + *delay))
            .collect();
        windows
            .iter()
            .enumerate()
            .map(|(k, (start, _))| {
                windows
                    .iter()
                    .enumerate()
                    .filter(|(i, (a, b))| *i == k || (a <= start && start < b))
                    .count()
            })
            .max()
            .unwrap_or(0)
    }
}

// --------------------------------------------------------------- state

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[allow(dead_code)] // some helpers are the history half's
impl FakeState {
    fn inner(&self) -> MutexGuard<'_, Inner> {
        lock(&self.inner)
    }

    pub(crate) fn fixture(&self) -> &FixtureSource {
        &self.fixture
    }

    pub(crate) fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    pub(crate) fn options_tier(&self) -> OptionsTier {
        self.inner().options_tier
    }

    pub(crate) fn indices_tier(&self) -> IndicesTier {
        self.inner().indices_tier
    }

    pub(crate) fn stocks_tier(&self) -> StocksTier {
        self.inner().stocks_tier
    }

    /// The underlying of `root` and the root's settlement, when the fake
    /// serves it.
    pub(crate) fn served(&self, root: &str) -> Option<(String, Settlement)> {
        let underlying = underlying_of_root(root)?;
        self.fixture.config_of(&underlying)?;
        let settlement = settlement_for_root(&underlying, root)?;
        Some((underlying, settlement))
    }

    /// The synthetic level of a served `underlying` at `at`.
    pub(crate) fn spot_of(&self, underlying: &str, at: DateTime<Utc>) -> f64 {
        self.fixture
            .history_spot_of(underlying, at)
            .unwrap_or_default()
    }

    /// Whether the fake has `symbol` as an index (or, `index` false, a stock).
    pub(crate) fn has_symbol(&self, symbol: &str, index: bool) -> bool {
        is_index(symbol) == index && self.fixture.config_of(symbol).is_some()
    }

    /// The contracts of `(root, expiry)` at `at`: the fixture's strikes
    /// around the synthetic spot at `at`, plus any registered ones, both
    /// rights. Empty for a root the fake does not serve or an expiry before
    /// `at`'s market date.
    pub(crate) fn contracts_for(
        &self,
        root: &str,
        expiry: NaiveDate,
        at: DateTime<Utc>,
    ) -> Vec<OptionContract> {
        let Some((underlying, settlement)) = self.served(root) else {
            return Vec::new();
        };
        let today = market_date(at);
        if expiry < today {
            return Vec::new();
        }
        let spot = self.spot_of(&underlying, at);
        let mut strikes: BTreeSet<Decimal> = self
            .fixture
            .strikes_of(&underlying, spot, (expiry - today).num_days())
            .into_iter()
            .map(|k| k.normalize())
            .collect();
        for contract in &self.inner().registered {
            if contract.root == root && contract.expiry == expiry {
                strikes.insert(contract.strike.normalize());
            }
        }
        let mut out = Vec::with_capacity(strikes.len() * 2);
        for strike in strikes {
            for right in [Right::Call, Right::Put] {
                out.push(OptionContract {
                    underlying: underlying.clone(),
                    root: root.to_string(),
                    expiry,
                    settlement,
                    strike,
                    right,
                    multiplier: 100,
                });
            }
        }
        out
    }

    /// Registered expiries of `root`.
    fn registered_expiries(&self, root: &str) -> BTreeSet<NaiveDate> {
        self.inner()
            .registered
            .iter()
            .filter(|c| c.root == root)
            .map(|c| c.expiry)
            .collect()
    }

    /// The failure to apply to this request, if any (counting down a
    /// `fail_times`).
    fn take_failure(&self, endpoint: Endpoint) -> Option<Failure> {
        let mut inner = self.inner();
        let (failure, remaining) = inner.failures.get_mut(&endpoint)?;
        let failure = failure.clone();
        match remaining {
            None => {}
            Some(0) => {
                inner.failures.remove(&endpoint);
                return None;
            }
            Some(n) => {
                *n -= 1;
                if *n == 0 {
                    inner.failures.remove(&endpoint);
                }
            }
        }
        Some(failure)
    }

    fn allowed(&self, endpoint: Endpoint) -> bool {
        let (options, indices, stocks) = {
            let inner = self.inner();
            (inner.options_tier, inner.indices_tier, inner.stocks_tier)
        };
        match endpoint {
            // The vendor's Index Data access table: VALUE has "Price" (the
            // at-time/history endpoint) but not "Price Snapshot", and the
            // spec marks /index/snapshot/price `x-min-subscription:
            // standard`, /index/snapshot/ohlc likewise. So on Indices Value
            // the live spot and the day range are refused.
            Endpoint::IndexSnapshotPrice | Endpoint::IndexSnapshotOhlc => {
                indices >= IndicesTier::Standard
            }
            Endpoint::IndexAtTimePrice => indices >= IndicesTier::Value,
            Endpoint::StockSnapshotQuote
            | Endpoint::StockSnapshotOhlc
            | Endpoint::StockAtTimeQuote => stocks >= StocksTier::Value,
            Endpoint::OptionSnapshotGreeksFirstOrder | Endpoint::OptionHistoryGreeksFirstOrder => {
                options >= OptionsTier::Standard
            }
            Endpoint::OptionSnapshotGreeksAll | Endpoint::OptionHistoryGreeksAll => {
                options == OptionsTier::Pro
            }
            _ => true,
        }
    }

    /// The terminal's 403 for an endpoint above the configured tier.
    pub(crate) fn refusal(&self, endpoint: Endpoint) -> ResponseTemplate {
        let (options, indices, stocks) = {
            let inner = self.inner();
            (inner.options_tier, inner.indices_tier, inner.stocks_tier)
        };
        let (family, need, have) = match endpoint {
            Endpoint::IndexSnapshotPrice | Endpoint::IndexSnapshotOhlc => {
                ("index", "standard", indices.as_str())
            }
            Endpoint::IndexAtTimePrice | Endpoint::IndexHistoryEod => {
                ("index", "value", indices.as_str())
            }
            Endpoint::StockSnapshotQuote | Endpoint::StockSnapshotOhlc
                if stocks >= StocksTier::Value =>
            {
                // The venue, not the endpoint: `nqb` is real time.
                ("stock", "standard", stocks.as_str())
            }
            Endpoint::StockSnapshotQuote
            | Endpoint::StockSnapshotOhlc
            | Endpoint::StockHistoryEod
            | Endpoint::StockAtTimeQuote => ("stock", "value", stocks.as_str()),
            Endpoint::OptionSnapshotGreeksAll | Endpoint::OptionHistoryGreeksAll => {
                ("option", "professional", options.as_str())
            }
            _ => ("option", "standard", options.as_str()),
        };
        let have = if have == "none" { "free" } else { have };
        tier_refusal(&format!(
            "Requesting an {family} endpoint requiring a {need} subscription, but you only \
             have a {} subscription. Please consider upgrading! \
             ( https://www.thetadata.net/subscribe )",
            have.to_ascii_uppercase()
        ))
    }

    // ------------------------------------------------------------ dispatch

    fn handle(&self, request: &Request) -> ResponseTemplate {
        let path = request.url.path().to_string();
        let raw_query = request.url.query().unwrap_or("").to_string();
        let query: Vec<(String, String)> = request
            .url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        let endpoint = path.strip_prefix("/v3").and_then(Endpoint::from_path);
        let params = Params {
            pairs: query.clone(),
        };
        let (template, delay) = self.answer(endpoint, &path, &params);
        {
            let mut inner = self.inner();
            if inner.log.len() >= LOG_CAP {
                inner.log.remove(0);
            }
            inner.log.push((
                LoggedRequest {
                    endpoint,
                    path,
                    raw_query,
                    query,
                    at: Instant::now(),
                },
                delay,
            ));
        }
        if delay.is_zero() {
            template
        } else {
            template.set_delay(delay)
        }
    }

    fn answer(
        &self,
        endpoint: Option<Endpoint>,
        path: &str,
        params: &Params,
    ) -> (ResponseTemplate, Duration) {
        let mut delay = self.inner().latency;
        if !path.starts_with("/v3/") {
            let status = if path.starts_with("/v2/") { 410 } else { 404 };
            return (text(status, "NO_IMPL"), delay);
        }
        if path == "/v3/terminal/shutdown" {
            return (text(200, "SHUTTING DOWN"), delay);
        }
        let Some(endpoint) = endpoint else {
            return (text(404, "NO_IMPL"), delay);
        };
        match self.take_failure(endpoint) {
            Some(Failure::Status(status)) => return (text(status, "ERROR"), delay),
            Some(Failure::StatusBody(status, body)) => return (text(status, &body), delay),
            Some(Failure::Body {
                status,
                content_type,
                body,
            }) => {
                return (
                    ResponseTemplate::new(status).set_body_raw(body.into_bytes(), &content_type),
                    delay,
                )
            }
            Some(Failure::EmptyResponse) => return (json_rows(Vec::new()), delay),
            Some(Failure::Delay(d)) => delay = d,
            None => {}
        }
        if endpoint == Endpoint::MddsStatus {
            let mdds = self.inner().mdds.clone();
            return (text(200, mdds.as_wire()), delay);
        }
        if self.inner().mdds != MddsStatus::Connected {
            return (text(474, "DISCONNECTED"), delay);
        }
        let refused = params
            .symbols()
            .iter()
            .any(|s| self.inner().refused_symbols.contains(s));
        if refused || !self.allowed(endpoint) {
            return (self.refusal(endpoint), delay);
        }
        let answer = match endpoint {
            Endpoint::IndexSnapshotPrice => self.index_price(params),
            Endpoint::IndexSnapshotOhlc => self.index_ohlc(params),
            Endpoint::IndexHistoryEod => self.eod(params, true),
            Endpoint::StockHistoryEod => self.eod(params, false),
            Endpoint::StockSnapshotQuote | Endpoint::StockSnapshotOhlc => {
                self.stock_snapshot(endpoint, params)
            }
            Endpoint::OptionListExpirations => self.list_expirations(params),
            Endpoint::OptionSnapshotQuote
            | Endpoint::OptionSnapshotOhlc
            | Endpoint::OptionSnapshotOpenInterest
            | Endpoint::OptionSnapshotGreeksFirstOrder
            | Endpoint::OptionSnapshotGreeksAll => self.option_snapshot(endpoint, params),
            Endpoint::MddsStatus
            | Endpoint::IndexAtTimePrice
            | Endpoint::StockAtTimeQuote
            | Endpoint::OptionListContractsQuote
            | Endpoint::OptionAtTimeQuote
            | Endpoint::OptionHistoryGreeksFirstOrder
            | Endpoint::OptionHistoryGreeksAll => {
                return (history::respond(self, endpoint, params), delay)
            }
        };
        let template = match answer {
            Ok(rows) => render(params, rows),
            Err(template) => template,
        };
        (template, delay)
    }

    // ------------------------------------------------------------ live

    fn index_price(&self, params: &Params) -> Result<Vec<Value>, ResponseTemplate> {
        let symbol = params.symbol()?;
        if !self.has_symbol(&symbol, true) {
            return Err(no_data());
        }
        let (at, _) = snapshot_instant(self.now());
        let spot = round_cents(self.spot_of(&symbol, at));
        Ok(vec![json!({
            "symbol": symbol,
            "price": spot,
            "timestamp": ny(at),
            "ext": 0,
        })])
    }

    /// `/index/snapshot/ohlc`: the session's bar so far, or the last one's.
    fn index_ohlc(&self, params: &Params) -> Result<Vec<Value>, ResponseTemplate> {
        let symbol = params.symbol()?;
        if !self.has_symbol(&symbol, true) {
            return Err(no_data());
        }
        let (at, _) = snapshot_instant(self.now());
        let mut row = self.day_bar(&symbol, at, (0, 0));
        row["symbol"] = json!(symbol);
        Ok(vec![row])
    }

    /// The bar of `at`'s session up to `at` (no `symbol`), with this `(volume,
    /// count)`.
    fn day_bar(&self, symbol: &str, at: DateTime<Utc>, traded: (u64, u64)) -> Value {
        let price = round_cents(self.spot_of(symbol, at));
        let open = open_instant(market_date(at)).with_timezone(&Utc);
        let open = round_cents(self.spot_of(symbol, open));
        json!({
            "timestamp": ny(at),
            "open": open, "high": open.max(price), "low": open.min(price), "close": price,
            "volume": traded.0, "count": traded.1, "ext": 0,
        })
    }

    /// `/stock/snapshot/{quote,ohlc}`: a two-cent market around the price in
    /// the session, an absurd one after it; the day bar's close is the price
    /// either way.
    fn stock_snapshot(
        &self,
        endpoint: Endpoint,
        params: &Params,
    ) -> Result<Vec<Value>, ResponseTemplate> {
        let symbol = params.symbol()?;
        let real_time = params.venue()?;
        let (tier, delayed_nqb) = {
            let inner = self.inner();
            (inner.stocks_tier, inner.delayed_nqb)
        };
        if real_time && tier == StocksTier::Value && !delayed_nqb {
            return Err(real_time_venue_refusal());
        }
        if !self.has_symbol(&symbol, false) {
            return Err(no_data());
        }
        let late = !real_time || tier == StocksTier::Value;
        let seen = self.now() - chrono::Duration::minutes(if late { 15 } else { 0 });
        let (at, live) = snapshot_instant(seen);
        let price = round_cents(self.spot_of(&symbol, at));
        let mut row = if endpoint == Endpoint::StockSnapshotOhlc {
            self.day_bar(&symbol, at, (1_000_000, 5_000))
        } else if live {
            stock_quote_row(price, at, true)
        } else {
            // The evening session runs to 20:00.
            stock_quote_row(price, seen.min(at + chrono::Duration::hours(4)), false)
        };
        row["symbol"] = json!(symbol);
        Ok(vec![row])
    }

    /// `/index/history/eod`, `/stock/history/eod`: one row per trading day of `start_date..=end_date`
    /// whose report exists (it is generated at 17:15 New York).
    fn eod(&self, params: &Params, index: bool) -> Result<Vec<Value>, ResponseTemplate> {
        let symbol = params.symbol()?;
        let start = params.date("start_date")?;
        let end = params.date("end_date")?;
        if !self.has_symbol(&symbol, index) {
            return Err(no_data());
        }
        if !index && start < first_date_stocks(self.stocks_tier(), true) {
            return Err(self.refusal(Endpoint::StockHistoryEod));
        }
        let now = self.now();
        let today = market_date(now);
        let report_time = NaiveTime::from_hms_opt(17, 15, 0).unwrap_or_default();
        let report_due = crate::thetadata::wire::utc_to_ny(now).time() >= report_time;
        let mut rows = Vec::new();
        let mut day = start;
        while day <= end && rows.len() < 400 {
            let reported = day < today || (day == today && report_due);
            if is_trading_day(day) && reported {
                let open_at = open_instant(day).with_timezone(&Utc);
                let close_at = close_instant(day).with_timezone(&Utc);
                let open = round_cents(self.spot_of(&symbol, open_at));
                let close = round_cents(self.spot_of(&symbol, close_at));
                let created = day.and_time(report_time);
                rows.push(json!({
                    "created": format!("{}", created.format("%Y-%m-%dT%H:%M:%S%.3f")),
                    "last_trade": ny(close_at),
                    "open": open,
                    "high": open.max(close),
                    "low": open.min(close),
                    "close": close,
                    "volume": 0, "count": 0,
                    "bid_size": 0, "bid_exchange": 0, "bid": 0.0, "bid_condition": 0,
                    "ask_size": 0, "ask_exchange": 0, "ask": 0.0, "ask_condition": 0,
                    "ext": 0,
                }));
            }
            let Some(next) = day.succ_opt() else { break };
            day = next;
        }
        if rows.is_empty() {
            return Err(no_data());
        }
        Ok(rows)
    }

    /// `/option/list/expirations`: what the fixture lists from today, any
    /// registered expiry, and some expired ones (the real list goes back to
    /// 2012).
    fn list_expirations(&self, params: &Params) -> Result<Vec<Value>, ResponseTemplate> {
        let root = params.symbol()?;
        let Some((underlying, _)) = self.served(&root) else {
            return Err(no_data());
        };
        let today = market_date(self.now());
        let mut expiries: BTreeSet<NaiveDate> = self
            .fixture
            .listed_expirations_of(&underlying, today)
            .into_iter()
            .filter(|e| e.root == root)
            .map(|e| e.expiry)
            .collect();
        expiries.extend(self.registered_expiries(&root));
        expiries.extend(past_expirations(&root, today));
        Ok(expiries
            .into_iter()
            .map(|e| json!({"symbol": root, "expiration": e.format("%Y-%m-%d").to_string(), "ext": 0}))
            .collect())
    }

    fn option_snapshot(
        &self,
        endpoint: Endpoint,
        params: &Params,
    ) -> Result<Vec<Value>, ResponseTemplate> {
        let root = params.symbol()?;
        let expiry = params.expiration()?;
        // Outside the session a snapshot is the last session's last message,
        // stamped then (the vendor: "Outside market hours it returns values
        // from the most recent trading session"), and a contract whose
        // expiry session has ended is gone ("Contracts are removed after
        // their expiration date's trading session") — as is an AM monthly
        // on its own expiry date ("there won't be data the same day").
        let (now, live) = snapshot_instant(self.now());
        let session = market_date(now);
        let Some((underlying, settlement)) = self.served(&root) else {
            return Err(no_data());
        };
        let am = settlement == Settlement::Am;
        if expiry == session && (am || !live) {
            return Err(no_data());
        }
        let contracts = params.filter(self.contracts_for(&root, expiry, now))?;
        if contracts.is_empty() {
            return Err(no_data());
        }
        let spot = self.spot_of(&underlying, now);
        let today = market_date(now);
        let oi_stamp =
            ny_naive(today.and_time(NaiveTime::from_hms_opt(6, 30, 0).unwrap_or_default()));
        Ok(contracts
            .iter()
            .map(|c| {
                let q = self.fixture.quote_at_spot(c, spot, now);
                let data = match endpoint {
                    Endpoint::OptionSnapshotOhlc => {
                        let k = strike_int(c);
                        let volume = q.volume.map_or(((k / 5) % 11) * 17, u64::cast_signed);
                        let mark = decimal_f64(q.mark);
                        json!({
                            "open": mark, "high": mark, "low": mark, "close": mark,
                            "volume": volume, "count": volume / 3,
                            "timestamp": ny(now), "ext": 0,
                        })
                    }
                    Endpoint::OptionSnapshotOpenInterest => {
                        let k = strike_int(c);
                        json!({
                            "open_interest": q
                                .open_interest
                                .map_or(((k / 5) % 13) * 101, u64::cast_signed),
                            "timestamp": oi_stamp.clone(),
                            "ext": 0,
                        })
                    }
                    Endpoint::OptionSnapshotGreeksFirstOrder => greeks_row(&q, spot, now, false),
                    Endpoint::OptionSnapshotGreeksAll => greeks_row(&q, spot, now, true),
                    _ => quote_row(&q, now),
                };
                contract_entry(c, vec![data])
            })
            .collect())
    }
}

/// The instant a live snapshot answers for, and whether the session is on:
/// `now` from the open to the close of a trading day; otherwise the close of
/// the most recent session (after today's close, today's; before the open
/// or on a day without a session, the previous trading day's).
pub(crate) fn snapshot_instant(now: DateTime<Utc>) -> (DateTime<Utc>, bool) {
    let today = market_date(now);
    if is_trading_day(today) {
        let open = open_instant(today).with_timezone(&Utc);
        let close = close_instant(today).with_timezone(&Utc);
        if now >= open && now <= close {
            return (now, true);
        }
        if now > close {
            return (close, false);
        }
    }
    let previous = previous_trading_day(today);
    (close_instant(previous).with_timezone(&Utc), false)
}

/// The expired expirations the real list still carries: SPXW and XSP, the ten
/// weekdays before `today`; SPX, the three third Fridays before it; a stock,
/// the three Fridays before it.
fn past_expirations(root: &str, today: NaiveDate) -> Vec<NaiveDate> {
    let daily = matches!(root, "SPXW" | "XSP");
    let mut out = Vec::new();
    let mut day = today;
    for _ in 0..200 {
        let Some(prev) = day.pred_opt() else { break };
        day = prev;
        let friday = day.weekday() == Weekday::Fri;
        let listed = match root {
            _ if daily => !matches!(day.weekday(), Weekday::Sat | Weekday::Sun),
            "SPX" => friday && (15..=21).contains(&day.day()),
            _ => friday,
        };
        if listed {
            out.push(day);
        }
        if out.len() >= if daily { 10 } else { 3 } {
            break;
        }
    }
    out
}

/// One stock quote row (no `symbol`: the at-time endpoint has none): a cent
/// either side of `price`, or — `tight` false, after hours — half and one and
/// a half times it.
pub(crate) fn stock_quote_row(price: f64, ts: DateTime<Utc>, tight: bool) -> Value {
    let (bid, ask) = if tight {
        (price - 0.01, price + 0.01)
    } else {
        (price * 0.5, price * 1.5)
    };
    json!({
        "timestamp": ny(ts),
        "bid_size": 3, "bid_exchange": 7, "bid": round_cents(bid), "bid_condition": 0,
        "ask_size": 2, "ask_exchange": 7, "ask": round_cents(ask), "ask_condition": 0,
        "ext": 0,
    })
}

fn strike_int(contract: &OptionContract) -> i64 {
    contract.strike.trunc().to_i64().unwrap_or(0)
}

fn decimal_f64(value: Option<Decimal>) -> f64 {
    value.and_then(|d| d.to_f64()).unwrap_or(0.0)
}

fn round_cents(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

// --------------------------------------------------------------- params

#[allow(dead_code)] // some helpers are the history half's
impl Params {
    pub(crate) fn get(&self, key: &str) -> Option<&str> {
        self.pairs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn format(&self) -> Option<&str> {
        self.get("format")
    }

    /// `symbol`, required, upper-cased.
    fn symbol(&self) -> Result<String, ResponseTemplate> {
        self.get("symbol")
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| invalid("symbol is required"))
    }

    /// Whether `venue` is the real-time one: `nqb` (the default) or
    /// `utp_cta`; anything else → 473.
    pub(crate) fn venue(&self) -> Result<bool, ResponseTemplate> {
        match self.get("venue") {
            None | Some("nqb") => Ok(true),
            Some("utp_cta") => Ok(false),
            Some(other) => Err(invalid(&format!("venue={other} is not a venue"))),
        }
    }

    /// `YYYYMMDD` or `YYYY-MM-DD`; missing or malformed → 473.
    pub(crate) fn date(&self, key: &str) -> Result<NaiveDate, ResponseTemplate> {
        let raw = self
            .get(key)
            .ok_or_else(|| invalid(&format!("{key} is required")))?;
        parse_date(raw).ok_or_else(|| invalid(&format!("{key}={raw} is not a date")))
    }

    /// `HH:MM:SS.SSS` or `HH:MM:SS`; missing or malformed → 473.
    pub(crate) fn time(&self, key: &str) -> Result<NaiveTime, ResponseTemplate> {
        let raw = self
            .get(key)
            .ok_or_else(|| invalid(&format!("{key} is required")))?;
        NaiveTime::parse_from_str(raw, "%H:%M:%S%.f")
            .ok()
            .filter(|_| raw.len() >= 8)
            .ok_or_else(|| invalid(&format!("{key}={raw} is not a time")))
    }

    /// `expiration`, required (no `*` here: Wingspan never sends it).
    pub(crate) fn expiration(&self) -> Result<NaiveDate, ResponseTemplate> {
        self.date("expiration")
    }

    /// `symbol` split on commas, trimmed and upper-cased.
    pub(crate) fn symbols(&self) -> Vec<String> {
        self.get("symbol")
            .map(|s| {
                s.split(',')
                    .map(|p| p.trim().to_ascii_uppercase())
                    .filter(|p| !p.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Apply the optional `strike` / `right` filters.
    pub(crate) fn filter(
        &self,
        contracts: Vec<OptionContract>,
    ) -> Result<Vec<OptionContract>, ResponseTemplate> {
        let strike = match self.get("strike") {
            None | Some("*") => None,
            Some(raw) => Some(
                Decimal::from_str(raw)
                    .map(|d| d.normalize())
                    .map_err(|_| invalid(&format!("strike={raw} is not a strike")))?,
            ),
        };
        let right = match self.get("right").map(str::to_ascii_lowercase).as_deref() {
            None | Some("both") => None,
            Some("call") => Some(Right::Call),
            Some("put") => Some(Right::Put),
            Some(other) => return Err(invalid(&format!("right={other} is not a right"))),
        };
        Ok(contracts
            .into_iter()
            .filter(|c| strike.is_none_or(|k| c.strike.normalize() == k))
            .filter(|c| right.is_none_or(|r| c.right == r))
            .collect())
    }
}

fn parse_date(raw: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(raw, "%Y%m%d")
        .ok()
        .filter(|_| raw.len() == 8)
        .or_else(|| NaiveDate::parse_from_str(raw, "%Y-%m-%d").ok())
}

// ----------------------------------------------------------- responses

/// A plain-text answer, as the terminal sends its errors.
fn text(status: u16, body: &str) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_raw(body.as_bytes().to_vec(), "text/plain")
}

fn invalid(why: &str) -> ResponseTemplate {
    text(473, &format!("INVALID_PARAMS: {why}"))
}

/// 472 NO_DATA.
pub(crate) fn no_data() -> ResponseTemplate {
    text(472, "NO_DATA")
}

/// A subscription refusal as a real terminal sends it: 403, a sentence, and
/// a content type that says JSON.
fn tier_refusal(sentence: &str) -> ResponseTemplate {
    ResponseTemplate::new(403).set_body_raw(sentence.as_bytes().to_vec(), "application/json")
}

/// What a real Stocks Value terminal answers `venue=nqb` with (captured
/// 2026-12-22): 400, not the 403 of the other tier refusals.
fn real_time_venue_refusal() -> ResponseTemplate {
    ResponseTemplate::new(400).set_body_raw(
        "Real time data unavailable with current stock subscription.\nPlease upgrade stock \
         subscription by contacting support@thetadata.net or specify \"venue=utp_cta\" for 15 \
         minute delayed data"
            .as_bytes()
            .to_vec(),
        "application/json",
    )
}

/// What an option history request for a date before the tier's first one
/// gets (the wording up to "subscription )." is a real terminal's; the tail
/// was cut off in the capture).
pub(crate) fn before_first_date_options(tier: OptionsTier) -> ResponseTemplate {
    tier_refusal(&format!(
        "Requesting options history requiring a PROFESSIONAL subscription, but you only have \
         a {} subscription ( https://thetadata.net/docs/Articles/Getting-Started/Subscriptions.html#options-data ). \
         Please consider upgrading!",
        tier.as_str().to_ascii_uppercase()
    ))
}

/// The first date the Options tier serves history for.
#[allow(dead_code)] // the history half's
pub(crate) fn first_date_options(tier: OptionsTier) -> NaiveDate {
    match tier {
        OptionsTier::Value => NaiveDate::from_ymd_opt(2020, 1, 1),
        OptionsTier::Standard => NaiveDate::from_ymd_opt(2016, 1, 1),
        OptionsTier::Pro => NaiveDate::from_ymd_opt(2012, 6, 1),
    }
    .unwrap_or_default()
}

/// The first date the Indices tier serves history for (`None`: never).
#[allow(dead_code)] // the history half's
pub(crate) fn first_date_indices(tier: IndicesTier) -> NaiveDate {
    match tier {
        IndicesTier::None => NaiveDate::MAX,
        IndicesTier::Value => NaiveDate::from_ymd_opt(2023, 1, 1).unwrap_or_default(),
        IndicesTier::Standard => NaiveDate::from_ymd_opt(2022, 1, 1).unwrap_or_default(),
        IndicesTier::Pro => NaiveDate::from_ymd_opt(2017, 1, 1).unwrap_or_default(),
    }
}

/// The first date the Stocks tier serves history for; `eod` is the end-of-day
/// report, which every tier has.
pub(crate) fn first_date_stocks(tier: StocksTier, eod: bool) -> NaiveDate {
    match tier {
        StocksTier::Free if !eod => Some(NaiveDate::MAX),
        StocksTier::Free => NaiveDate::from_ymd_opt(2023, 6, 1),
        StocksTier::Value => NaiveDate::from_ymd_opt(2021, 1, 1),
        StocksTier::Standard => NaiveDate::from_ymd_opt(2016, 1, 1),
        StocksTier::Pro => NaiveDate::from_ymd_opt(2012, 6, 1),
    }
    .unwrap_or_default()
}

/// An instant as the terminal prints it: New York wall time, milliseconds,
/// no zone.
pub(crate) fn ny(at: DateTime<Utc>) -> String {
    ny_naive(crate::thetadata::wire::utc_to_ny(at))
}

fn ny_naive(naive: chrono::NaiveDateTime) -> String {
    naive.format("%Y-%m-%dT%H:%M:%S%.3f").to_string()
}

/// `{"response": rows}` as JSON, whatever the request's `format`.
pub(crate) fn json_rows(rows: Vec<Value>) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(json_body(rows).into_bytes(), "application/json")
}

/// `rows` in the format the request asked for: JSON for `format=json`,
/// NDJSON for `ndjson`, a crude table for `html`, and CSV otherwise — the
/// terminal's default, so a client that forgets `format=json` gets CSV.
pub(crate) fn render(params: &Params, rows: Vec<Value>) -> ResponseTemplate {
    match params.format().map(str::to_ascii_lowercase).as_deref() {
        Some("json") => json_rows(rows),
        Some("ndjson") => {
            let body: String = flatten(&rows)
                .iter()
                .map(|row| {
                    let mut line = String::new();
                    write_object(&row.iter().cloned().collect(), &mut line);
                    line + "\n"
                })
                .collect();
            ResponseTemplate::new(200).set_body_raw(body.into_bytes(), "application/x-ndjson")
        }
        Some("html") => {
            let body = format!(
                "<!DOCTYPE html><html><body><pre>{}</pre></body></html>",
                csv_body(&rows)
            );
            ResponseTemplate::new(200).set_body_raw(body.into_bytes(), "text/html")
        }
        _ => ResponseTemplate::new(200).set_body_raw(csv_body(&rows).into_bytes(), "text/csv"),
    }
}

/// `{"contract": {…}, "data": [...]}` — one option entry.
pub(crate) fn contract_entry(contract: &OptionContract, data: Vec<Value>) -> Value {
    json!({
        "contract": {
            "symbol": contract.root,
            "expiration": contract.expiry.format("%Y-%m-%d").to_string(),
            "strike": contract.strike.to_f64().unwrap_or(0.0),
            "right": match contract.right { Right::Call => "CALL", Right::Put => "PUT" },
        },
        "data": Value::Array(data),
    })
}

/// One NBBO row from a fixture quote, stamped `ts`.
pub(crate) fn quote_row(q: &OptionQuote, ts: DateTime<Utc>) -> Value {
    json!({
        "timestamp": ny(ts),
        "bid_size": 10, "bid_exchange": 5, "bid": decimal_f64(q.bid), "bid_condition": 50,
        "ask_size": 10, "ask_exchange": 5, "ask": decimal_f64(q.ask), "ask_condition": 50,
        "ext": 0,
    })
}

/// One greeks row from a fixture quote, in Theta Data's units: theta per
/// calendar day (`/365` of the fixture's per-year), vega per 1.00 of vol
/// (the fixture's own). An expired contract (no IV) is the vendor's failed
/// solve: `implied_vol 0`, `iv_error 100`, greeks 0.
pub(crate) fn greeks_row(q: &OptionQuote, spot: f64, ts: DateTime<Utc>, all: bool) -> Value {
    let hint = q.greeks_hint.unwrap_or_default();
    let solved = q.iv_hint.is_some();
    let g = |v: Option<f64>| if solved { v.unwrap_or(0.0) } else { 0.0 };
    let mut row = Map::new();
    let mut put = |k: &str, v: Value| {
        row.insert(k.to_string(), v);
    };
    put("timestamp", json!(ny(ts)));
    put("bid", json!(decimal_f64(q.bid)));
    put("ask", json!(decimal_f64(q.ask)));
    put("delta", json!(g(hint.delta)));
    put("theta", json!(g(hint.theta) / 365.0));
    put("vega", json!(g(hint.vega)));
    put("rho", json!(0.0));
    put("epsilon", json!(0.0));
    put("lambda", json!(0.0));
    put("implied_vol", json!(q.iv_hint.unwrap_or(0.0)));
    put("iv_error", json!(if solved { 0.0 } else { 100.0 }));
    put("underlying_timestamp", json!(ny(ts)));
    put("underlying_price", json!(round_cents(spot)));
    if all {
        put("gamma", json!(g(hint.gamma)));
        for k in [
            "vanna",
            "charm",
            "vomma",
            "veta",
            "speed",
            "zomma",
            "color",
            "ultima",
            "d1",
            "d2",
            "dual_delta",
            "dual_gamma",
        ] {
            put(k, json!(0.0));
        }
    }
    put("ext", json!(0));
    Value::Object(row)
}

// ------------------------------------------------------------ rendering

/// A fixed, non-alphabetical position for a key (FNV-1a), so the fake's key
/// order is shuffled but reproducible.
fn key_rank(key: &str) -> u64 {
    key.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn ordered(map: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut entries: Vec<_> = map.iter().collect();
    entries.sort_by_key(|(k, _)| key_rank(k));
    entries
}

/// A number the way the vendor prints it, by field: prices with two
/// decimals, strikes with three, integers as integers, anything else at
/// full precision.
fn number(key: Option<&str>, n: &serde_json::Number) -> String {
    if n.is_i64() || n.is_u64() {
        return n.to_string();
    }
    let v = n.as_f64().unwrap_or(0.0);
    match key {
        Some("bid" | "ask" | "price" | "open" | "high" | "low" | "close" | "underlying_price") => {
            format!("{v:.2}")
        }
        Some("strike") => format!("{v:.3}"),
        _ => {
            let s = format!("{v}");
            if s.contains(['.', 'e', 'E', 'N', 'i']) {
                s
            } else {
                format!("{s}.0")
            }
        }
    }
}

fn write_value(key: Option<&str>, value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => write_object(map, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(None, item, out);
            }
            out.push(']');
        }
        Value::Number(n) => out.push_str(&number(key, n)),
        other => out.push_str(&other.to_string()),
    }
}

fn write_object(map: &Map<String, Value>, out: &mut String) {
    out.push('{');
    for (i, (k, v)) in ordered(map).into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&Value::String(k.clone()).to_string());
        out.push(':');
        write_value(Some(k), v, out);
    }
    out.push('}');
}

fn json_body(rows: Vec<Value>) -> String {
    let mut out = String::from("{\"response\":");
    write_value(None, &Value::Array(rows), &mut out);
    out.push('}');
    out
}

/// Option entries flattened to one row per data row (contract fields
/// first), flat rows as they are.
fn flatten(rows: &[Value]) -> Vec<Vec<(String, Value)>> {
    let mut out = Vec::new();
    for row in rows {
        let Value::Object(map) = row else { continue };
        match (map.get("contract"), map.get("data")) {
            (Some(Value::Object(contract)), Some(Value::Array(data))) => {
                for item in data {
                    let mut flat: Vec<(String, Value)> =
                        ["symbol", "expiration", "strike", "right"]
                            .iter()
                            .filter_map(|k| contract.get(*k).map(|v| ((*k).to_string(), v.clone())))
                            .collect();
                    if let Value::Object(fields) = item {
                        flat.extend(
                            ordered(fields)
                                .into_iter()
                                .map(|(k, v)| (k.clone(), v.clone())),
                        );
                    }
                    out.push(flat);
                }
            }
            _ => out.push(
                ordered(map)
                    .into_iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            ),
        }
    }
    out
}

fn csv_body(rows: &[Value]) -> String {
    let flat = flatten(rows);
    let Some(first) = flat.first() else {
        return String::new();
    };
    let header: Vec<&str> = first.iter().map(|(k, _)| k.as_str()).collect();
    let mut out = header.join(",") + "\r\n";
    for row in &flat {
        let cells: Vec<String> = header
            .iter()
            .map(|h| {
                row.iter()
                    .find(|(k, _)| k == h)
                    .map(|(k, v)| match v {
                        Value::Number(n) => number(Some(k), n),
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    })
                    .unwrap_or_default()
            })
            .collect();
        out.push_str(&cells.join(","));
        out.push_str("\r\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_shuffled_but_fixed_and_numbers_are_printed_like_the_vendor() {
        let row = json!({
            "timestamp": "2026-08-31T12:00:00.000",
            "bid": 1.5, "ask": 155.15, "bid_size": 10, "ask_size": 25,
            "bid_exchange": 5, "ask_exchange": 5, "bid_condition": 50, "ask_condition": 50,
            "ext": 0,
        });
        let entry = json!({
            "contract": {"symbol": "SPXW", "expiration": "2026-09-18", "strike": 7750.0, "right": "PUT"},
            "data": [row],
        });
        let body = json_body(vec![entry.clone()]);
        assert!(body.contains("\"bid\":1.50"), "{body}");
        assert!(body.contains("\"ask\":155.15"), "{body}");
        assert!(body.contains("\"strike\":7750.000"), "{body}");
        assert!(body.contains("\"bid_size\":10"), "{body}");
        // Not alphabetical, but the same every time.
        let keys: Vec<&str> = {
            let mut ks: Vec<&str> = row
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            ks.sort_by_key(|k| key_rank(k));
            ks
        };
        let mut alphabetical = keys.clone();
        alphabetical.sort_unstable();
        assert_ne!(keys, alphabetical);
        assert_eq!(body, json_body(vec![entry.clone()]));
        // It is still JSON, and it reads back.
        let back: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(back["response"][0]["data"][0]["ask"], json!(155.15));

        let csv = csv_body(&[entry]);
        assert!(csv.starts_with("symbol,expiration,strike,right,"), "{csv}");
        assert!(csv.contains("SPXW,2026-09-18,7750.000,PUT,"), "{csv}");
        assert!(csv.ends_with("\r\n"));
    }

    #[test]
    fn tiers_parse_from_their_flag_spellings() {
        assert_eq!("pro".parse::<OptionsTier>(), Ok(OptionsTier::Pro));
        assert_eq!("Standard".parse::<OptionsTier>(), Ok(OptionsTier::Standard));
        assert!("gold".parse::<OptionsTier>().is_err());
        assert_eq!("none".parse::<IndicesTier>(), Ok(IndicesTier::None));
        assert_eq!(IndicesTier::Value.as_str(), "value");
        for tier in ["free", "value", "standard", "pro"] {
            assert_eq!(tier.parse::<StocksTier>().unwrap().as_str(), tier);
        }
        assert!("none".parse::<StocksTier>().is_err());
        assert_eq!(StocksTier::default(), StocksTier::Value);
        assert!(IndicesTier::None < IndicesTier::Value);
        assert!(OptionsTier::Value < OptionsTier::Pro);
    }

    #[test]
    fn past_expirations_are_weekdays_or_third_fridays() {
        let today = NaiveDate::from_ymd_opt(2026, 8, 31).unwrap();
        let spxw = past_expirations("SPXW", today);
        assert_eq!(spxw.len(), 10);
        assert!(spxw.iter().all(|d| *d < today && is_weekday(*d)));
        let spx = past_expirations("SPX", today);
        assert_eq!(
            spx,
            vec![
                NaiveDate::from_ymd_opt(2026, 8, 21).unwrap(),
                NaiveDate::from_ymd_opt(2026, 7, 17).unwrap(),
                NaiveDate::from_ymd_opt(2026, 6, 19).unwrap(),
            ]
        );
        assert_eq!(past_expirations("XSP", today), spxw);
        let acme = past_expirations("ACME", today);
        assert_eq!(acme.len(), 3);
        assert!(acme.iter().all(|d| d.weekday() == Weekday::Fri));
    }

    fn is_weekday(d: NaiveDate) -> bool {
        !matches!(d.weekday(), Weekday::Sat | Weekday::Sun)
    }

    #[test]
    fn fake_now_is_noon_in_new_york_on_a_monday() {
        let now = fake_now();
        assert_eq!(now.to_rfc3339(), "2026-08-31T16:00:00+00:00");
        assert_eq!(ny(now), "2026-08-31T12:00:00.000");
        assert_eq!(market_date(now).weekday(), Weekday::Mon);
    }
}
