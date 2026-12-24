//! What the Model tab's underlying row is made of: the day range and the
//! at-the-money quotes its implied vol is solved from.
//!
//! Both are extras beside the market, so most of this is about what they must
//! *not* do: change a provider's health, add a degraded sentence, answer from
//! another rung than the price beside them, spend a request that was already
//! made, show today's high while travelling, or outlive a change of symbol.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use tokio::sync::Notify;
use wingspan_core::contract::{OptionContract, Settlement};
use wingspan_core::market::{Health, OptionQuote, UnderlyingQuote};
use wingspan_marketdata::testing::thetadata::{
    fake_now, Failure, FakeTerminalConfig, FakeThetaTerminal, IndicesTier,
};
use wingspan_marketdata::testing::FailingSource;
use wingspan_marketdata::{
    provider, ChainExpiry, Clock, DayRange, Endpoint, ExpiryKind, FixedClock, FixtureSource,
    GreeksMode, MarketDataError, MarketService, OptionQuoteSource, ProviderRegistry, RefreshConfig,
    Result, SpotSource, ThetaData, ThetaDataConfig, TravelClock, UnderlyingSwitch,
};

const DOUBLE: &str = "double";

fn day(m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, m, d).unwrap()
}

/// New York is UTC-4 on every date used here.
fn ny(m: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, m, d, h + 4, mi, 0).unwrap()
}

fn c(code: &str) -> OptionContract {
    OptionContract::from_tos_code_any(code, 100).unwrap()
}

fn expiry(root: &str, expiry: NaiveDate) -> ChainExpiry {
    ChainExpiry {
        expiry,
        root: root.into(),
        settlement: if root == "SPX" {
            Settlement::Am
        } else {
            Settlement::Pm
        },
        kind: ExpiryKind::Unknown,
    }
}

/// The demo market, a day range the test sets, and a list of what was asked.
#[derive(Debug)]
struct Double {
    inner: FixtureSource,
    range: Mutex<Option<DayRange>>,
    ranges: Mutex<Vec<String>>,
    quoted: Mutex<Vec<Vec<OptionContract>>>,
    gated: AtomicBool,
    entered: Notify,
    release: Notify,
}

impl Double {
    fn new(clock: &Arc<TravelClock>) -> Arc<Self> {
        Arc::new(Self {
            inner: FixtureSource::demo()
                .with_clock(clock.clone())
                .with_history_anchor(fake_now()),
            range: Mutex::new(Some(range_of(day(8, 31)))),
            ranges: Mutex::default(),
            quoted: Mutex::default(),
            gated: AtomicBool::new(false),
            entered: Notify::new(),
            release: Notify::new(),
        })
    }

    fn set_range(&self, range: Option<DayRange>) {
        *self.range.lock().unwrap() = range;
    }

    fn ranges(&self) -> Vec<String> {
        self.ranges.lock().unwrap().clone()
    }

    fn quote_calls(&self) -> usize {
        self.quoted.lock().unwrap().len()
    }

    async fn gate(&self) {
        if self.gated.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
    }
}

fn range_of(session: NaiveDate) -> DayRange {
    DayRange {
        open: Some(dec!(10)),
        high: Some(dec!(12)),
        low: Some(dec!(9)),
        session,
    }
}

#[async_trait]
impl SpotSource for Double {
    fn name(&self) -> &'static str {
        DOUBLE
    }

    async fn spot(&self, underlying: &str) -> Result<UnderlyingQuote> {
        self.inner.spot(underlying).await
    }

    async fn day_range(&self, underlying: &str) -> Result<DayRange> {
        self.ranges.lock().unwrap().push(underlying.to_string());
        self.gate().await;
        let range = self.range.lock().unwrap().clone();
        range.ok_or(MarketDataError::Timeout {
            provider: DOUBLE,
            timeout: Duration::from_secs(10),
        })
    }

    fn health(&self) -> Health {
        Health::Ready
    }
}

#[async_trait]
impl OptionQuoteSource for Double {
    fn name(&self) -> &'static str {
        DOUBLE
    }

    async fn quotes(&self, contracts: &[OptionContract]) -> Result<Vec<OptionQuote>> {
        self.quoted.lock().unwrap().push(contracts.to_vec());
        self.gate().await;
        // Lists no strike off the 10-point grid.
        let mut quotes = self.inner.quotes(contracts).await?;
        quotes.retain(|q| (q.contract.strike % dec!(10)).is_zero());
        Ok(quotes)
    }

    fn health(&self) -> Health {
        Health::Ready
    }
}

fn clock_at(at: DateTime<Utc>) -> Arc<TravelClock> {
    let clock = Arc::new(TravelClock::new(Arc::new(FixedClock(at))));
    clock.pin(Some(at));
    clock
}

fn service_over(source: &Arc<Double>, clock: &Arc<TravelClock>) -> Arc<MarketService> {
    let mut registry = ProviderRegistry::new();
    registry.both(source.clone());
    let ladder = [DOUBLE.to_string()];
    let chain = registry.chain(&ladder, &ladder).with_clock(clock.clone());
    let service = MarketService::new(Arc::new(chain), RefreshConfig::default())
        .with_clock(clock.clone() as Arc<dyn Clock>);
    service.set_universe(vec![c("SPX261016P7500")]);
    Arc::new(service)
}

async fn switch_to(service: &MarketService, symbol: &str) {
    let snapshot = service
        .preview_underlying(&service.live_chain(), symbol, Vec::new())
        .await
        .unwrap();
    service.switch_underlying(UnderlyingSwitch {
        underlying: symbol.into(),
        book: Vec::new(),
        snapshot,
        history: None,
    });
}

async fn travel(service: &MarketService, clock: &Arc<TravelClock>) {
    let mut registry = ProviderRegistry::new();
    registry.history(Arc::new(
        FixtureSource::demo()
            .with_clock(clock.clone())
            .with_history_anchor(fake_now()),
    ));
    let chain = Arc::new(registry.history_chain_at(ny(8, 27, 11, 0)).unwrap());
    let snapshot = service.preview(&chain, Vec::new()).await.unwrap();
    service.enter_history(chain, snapshot, Vec::new());
}

// ------------------------------------------------------------- day range

#[tokio::test(start_paused = true)]
async fn a_day_range_is_kept_for_one_cadence_per_product() {
    let clock = clock_at(fake_now());
    let source = Double::new(&clock);
    let service = service_over(&source, &clock);
    assert_eq!(service.day_range("SPX").await, None, "no snapshot yet");
    let snapshot = service.refresh_once().await.unwrap();
    assert!(source.ranges().is_empty(), "a refresh never asks for it");

    assert_eq!(service.day_range("SPX").await, Some(range_of(day(8, 31))));
    service.day_range("SPX").await;
    assert_eq!(source.ranges(), ["SPX"]);
    service.day_range("XSP").await;
    assert_eq!(source.ranges(), ["SPX", "XSP"]);
    // A product of another group is not asked about at all.
    assert_eq!(service.day_range("ACME").await, None);
    assert_eq!(source.ranges().len(), 2);

    // A failure is a `None`, kept as long, and says nothing anywhere.
    source.set_range(None);
    tokio::time::advance(Duration::from_secs(15)).await;
    assert_eq!(service.day_range("SPX").await, None);
    assert_eq!(service.day_range("SPX").await, None);
    assert_eq!(source.ranges().len(), 3);
    assert!(service.last_error().is_none());
    assert_eq!(service.current().unwrap(), snapshot);

    source.set_range(Some(range_of(day(8, 31))));
    tokio::time::advance(Duration::from_secs(15)).await;
    assert!(service.day_range("SPX").await.is_some());
}

#[tokio::test]
async fn an_earlier_sessions_range_is_dropped_while_open_and_kept_when_closed() {
    let friday = range_of(day(8, 28));
    // Monday before the bell: Friday's, dated.
    let clock = clock_at(ny(8, 31, 9, 0));
    let source = Double::new(&clock);
    source.set_range(Some(friday.clone()));
    let service = service_over(&source, &clock);
    service.refresh_once().await.unwrap();
    assert_eq!(service.day_range("SPX").await, Some(friday.clone()));
    // The bell, and the vendor has printed nothing yet: the same answer, even
    // from the cache, is no longer today's.
    clock.pin(Some(ny(8, 31, 9, 30)));
    assert_eq!(service.day_range("SPX").await, None);
    assert_eq!(source.ranges().len(), 1);
    // Saturday, and Labor Day (a weekday with no session) at noon.
    for at in [ny(8, 29, 12, 0), ny(9, 7, 12, 0)] {
        clock.pin(Some(at));
        assert_eq!(service.day_range("SPX").await, Some(friday.clone()), "{at}");
    }
}

#[tokio::test]
async fn time_travel_has_no_day_range_and_comes_back_to_a_fresh_one() {
    let clock = clock_at(fake_now());
    let source = Double::new(&clock);
    let service = service_over(&source, &clock);
    service.refresh_once().await.unwrap();
    assert!(service.day_range("SPX").await.is_some());
    travel(&service, &clock).await;
    assert_eq!(service.day_range("SPX").await, None);
    assert_eq!(source.ranges().len(), 1);
    service.leave_history();
    assert!(service.day_range("SPX").await.is_some());
    assert_eq!(source.ranges().len(), 2, "the cache went with the switch");
}

#[tokio::test]
async fn a_range_that_straddles_a_switch_is_neither_served_nor_kept() {
    let clock = clock_at(fake_now());
    let source = Double::new(&clock);
    let service = service_over(&source, &clock);
    service.refresh_once().await.unwrap();
    source.gated.store(true, Ordering::SeqCst);
    let asking = tokio::spawn({
        let service = service.clone();
        async move { service.day_range("SPX").await }
    });
    source.entered.notified().await;
    travel(&service, &clock).await;
    source.release.notify_one();
    assert_eq!(
        asking.await.unwrap(),
        None,
        "today's high at a past instant"
    );
    service.leave_history();
    service.day_range("SPX").await;
    assert_eq!(source.ranges().len(), 2);
}

/// The rung that served the price is the only one asked, however able the
/// others are.
#[tokio::test]
async fn only_the_rung_that_served_the_spot_is_asked() {
    let clock = clock_at(fake_now());
    let source = Double::new(&clock);
    let mut registry = ProviderRegistry::new();
    registry
        .both(Arc::new(FixtureSource::demo().with_clock(clock.clone())))
        .both(Arc::new(FailingSource::new(provider::SCHWAB, "no token")))
        .both(source.clone());
    let ladder = [provider::SCHWAB, provider::FIXTURE, DOUBLE].map(String::from);
    let chain = registry.chain(&ladder, &ladder).with_clock(clock.clone());
    let service = MarketService::new(Arc::new(chain), RefreshConfig::default())
        .with_clock(clock.clone() as Arc<dyn Clock>);
    service.refresh_once().await.unwrap();
    let range = service.day_range("SPX").await.unwrap();
    assert_eq!(range.open, Some(dec!(7759.38)), "the fixture's");
    assert!(source.ranges().is_empty());
}

// ------------------------------------------------------------ ATM quotes

#[tokio::test(start_paused = true)]
async fn atm_quotes_are_kept_for_one_cadence_and_say_nothing() {
    let clock = clock_at(fake_now());
    let source = Double::new(&clock);
    let service = service_over(&source, &clock);
    let expiries = [expiry("SPXW", day(9, 25)), expiry("SPXW", day(10, 2))];
    assert!(
        service.atm_quotes("SPX", &expiries).await.is_err(),
        "no level yet"
    );
    let before = service.refresh_once().await.unwrap();
    assert_eq!(source.quote_calls(), 1);

    let atm = service.atm_quotes("SPX", &expiries).await.unwrap();
    assert_eq!((atm.source.as_str(), atm.as_of), (DOUBLE, fake_now()));
    for e in &expiries {
        let of_expiry: Vec<_> = atm
            .quotes
            .iter()
            .filter(|q| e.contains(&q.contract))
            .collect();
        assert!(of_expiry.len() >= 2, "{e:?}");
        assert!(of_expiry
            .iter()
            .all(|q| (q.contract.strike - dec!(7750)).abs() <= dec!(50)));
    }
    service.atm_quotes("SPX", &expiries).await.unwrap();
    assert_eq!(source.quote_calls(), 2, "cached");
    service.atm_quotes("SPX", &expiries[..1]).await.unwrap();
    assert_eq!(source.quote_calls(), 3, "another set of expirations");
    tokio::time::advance(Duration::from_secs(15)).await;
    service.atm_quotes("SPX", &expiries).await.unwrap();
    assert_eq!(source.quote_calls(), 4);

    assert_eq!(service.current().unwrap(), before);
    let after = service.refresh_once().await.unwrap();
    assert_eq!(after.degraded, before.degraded);
    assert_eq!(after.quotes.len(), before.quotes.len(), "not in the book");
    assert!(service.atm_quotes("SPX", &[]).await.is_err());
}

#[tokio::test]
async fn xsp_is_centred_on_its_own_level_and_unlisted_strikes_are_just_absent() {
    let clock = clock_at(fake_now());
    let source = Double::new(&clock);
    let service = service_over(&source, &clock);
    service.set_universe(vec![c("XSP261016P750")]);
    service.refresh_once().await.unwrap();
    let atm = service
        .atm_quotes("XSP", &[expiry("XSP", day(9, 25))])
        .await
        .unwrap();
    let asked = source.quoted.lock().unwrap().last().unwrap().clone();
    assert!(asked
        .iter()
        .all(|q| q.root == "XSP" && (q.strike - dec!(775.03)).abs() <= dec!(5.03)));
    assert!(!atm.quotes.is_empty() && atm.quotes.len() < asked.len());
    // Not a product of the group on screen.
    let err = service
        .atm_quotes("ACME", &[expiry("ACME", day(9, 25))])
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no ACME level"), "{err}");
}

#[tokio::test]
async fn a_switch_drops_both_caches_and_travel_quotes_the_past() {
    let clock = clock_at(fake_now());
    let source = Double::new(&clock);
    let service = service_over(&source, &clock);
    service.refresh_once().await.unwrap();
    let expiries = [expiry("SPXW", day(9, 25))];
    let live = service.atm_quotes("SPX", &expiries).await.unwrap();
    service.day_range("SPX").await;

    switch_to(&service, "ACME").await;
    assert!(service.day_range("ACME").await.is_some());
    switch_to(&service, "SPX").await;
    let calls = source.quote_calls();
    service.atm_quotes("SPX", &expiries).await.unwrap();
    assert_eq!(source.quote_calls(), calls + 1);
    service.day_range("SPX").await;
    assert_eq!(source.ranges(), ["SPX", "ACME", "SPX"]);

    travel(&service, &clock).await;
    let past = service.atm_quotes("SPX", &expiries).await.unwrap();
    assert_eq!(past.as_of, ny(8, 27, 11, 0));
    assert_eq!(past.source, provider::FIXTURE);
    assert!(past.quotes.iter().all(|q| q.as_of == past.as_of));
    assert_ne!(past.quotes, live.quotes);
    service.leave_history();
    let calls = source.quote_calls();
    let back = service.atm_quotes("SPX", &expiries).await.unwrap();
    assert_eq!(back, live);
    assert_eq!(source.quote_calls(), calls + 1);
}

// ------------------------------------------------------------ Theta Data

fn theta(fake: &FakeThetaTerminal, mode: GreeksMode) -> Arc<ThetaData> {
    Arc::new(ThetaData::with_clock(
        ThetaDataConfig::new(&fake.base_url())
            .unwrap()
            .with_greeks(mode)
            .with_retries(0, Duration::from_millis(1), Duration::from_millis(1)),
        Arc::new(FixedClock(fake_now())),
    ))
}

fn theta_service(td: &Arc<ThetaData>, underlying: &str) -> MarketService {
    let clock: Arc<dyn Clock> = Arc::new(FixedClock(fake_now()));
    let mut registry = ProviderRegistry::new();
    registry.both(td.clone());
    let ladder = [provider::THETADATA.to_string()];
    let chain = registry.chain(&ladder, &ladder).with_clock(clock.clone());
    MarketService::new(
        Arc::new(chain),
        RefreshConfig {
            underlying: underlying.into(),
            ..RefreshConfig::default()
        },
    )
    .with_clock(clock)
}

/// The fake's level of `symbol`, in cents.
fn level(fake: &FakeThetaTerminal, symbol: &str, at: DateTime<Utc>) -> Decimal {
    let level = fake.fixture().history_spot_of(symbol, at).unwrap();
    format!("{level:.2}").parse::<Decimal>().unwrap()
}

#[tokio::test]
async fn an_index_day_range_is_one_request_to_its_own_endpoint() {
    let fake = FakeThetaTerminal::start().await;
    let td = theta(&fake, GreeksMode::Computed);
    let before = td.status();
    for symbol in ["SPX", "XSP"] {
        fake.clear_requests();
        let (open, now) = (
            level(&fake, symbol, ny(8, 31, 9, 30)),
            level(&fake, symbol, fake_now()),
        );
        assert_eq!(
            td.day_range(symbol).await.unwrap(),
            DayRange {
                open: Some(open),
                high: Some(open.max(now)),
                low: Some(open.min(now)),
                session: day(8, 31),
            }
        );
        let sent: Vec<_> = fake
            .requests()
            .into_iter()
            .map(|r| (r.path, r.raw_query))
            .collect();
        assert_eq!(
            sent,
            [(
                "/v3/index/snapshot/ohlc".to_string(),
                format!("symbol={symbol}&format=json")
            )]
        );
    }
    assert_eq!(*td.status(), *before, "nothing recorded");
}

/// A plan without the endpoint, a terminal that fails, and an empty answer:
/// three dashes, and the provider as healthy as it was.
#[tokio::test]
async fn an_index_without_a_day_range_leaves_the_provider_healthy() {
    let fake = FakeThetaTerminal::start().await;
    let td = theta(&fake, GreeksMode::Computed);
    let service = theta_service(&td, "SPX");
    service.set_universe(vec![c("SPX261016P7500")]);
    let before = service.refresh_once().await.unwrap();

    fake.set_indices_tier(IndicesTier::Value);
    let err = td.day_range("SPX").await.unwrap_err().to_string();
    assert!(
        err.contains("HTTP 403") && err.contains("Indices Standard or Pro"),
        "{err}"
    );
    fake.clear_requests();
    assert_eq!(service.day_range("SPX").await, None);
    assert_eq!(service.day_range("SPX").await, None);
    assert_eq!(fake.requests_to(Endpoint::IndexSnapshotOhlc).len(), 1);
    assert_eq!(SpotSource::health(&*td), Health::Ready);

    fake.set_indices_tier(IndicesTier::Standard);
    for failure in [Failure::Status(500), Failure::EmptyResponse] {
        fake.fail(Endpoint::IndexSnapshotOhlc, failure);
        assert!(td.day_range("SPX").await.is_err());
        assert_eq!(SpotSource::health(&*td), Health::Ready);
    }
    let after = service.refresh_once().await.unwrap();
    assert_eq!(after.degraded, before.degraded);
    assert!(service.last_error().is_none());
}

#[tokio::test]
async fn a_stocks_day_range_costs_no_request_of_its_own() {
    let fake = FakeThetaTerminal::start().await;
    let td = theta(&fake, GreeksMode::Computed);
    let err = td.day_range("ACME").await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "thetadata has no data for the ACME day range"
    );
    let service = theta_service(&td, "ACME");
    service.refresh_once().await.unwrap();
    fake.clear_requests();
    // Stocks Value: fifteen minutes late, like the price.
    let (open, seen) = (
        level(&fake, "ACME", ny(8, 31, 9, 30)),
        level(&fake, "ACME", ny(8, 31, 11, 45)),
    );
    let range = service.day_range("ACME").await.unwrap();
    assert_eq!(
        (range.open, range.high, range.low, range.session),
        (
            Some(open),
            Some(open.max(seen)),
            Some(open.min(seen)),
            day(8, 31)
        )
    );
    assert!(fake.requests().is_empty(), "{:?}", fake.requests());
    // Another stock's bar never stands in.
    assert!(td.day_range("AAPL").await.is_err());
}

#[tokio::test]
async fn atm_quotes_spend_one_quote_request_an_expiry_and_no_greeks() {
    let fake = FakeThetaTerminal::start_with(FakeTerminalConfig::default()).await;
    let td = theta(&fake, GreeksMode::ThetaData);
    let service = theta_service(&td, "SPX");
    service.set_universe(vec![c("SPX261016P7500")]);
    let before = service.refresh_once().await.unwrap();
    assert!(
        !fake
            .requests_to(Endpoint::OptionSnapshotGreeksFirstOrder)
            .is_empty(),
        "the book's greeks are Theta Data's"
    );
    fake.clear_requests();
    let expiries = [expiry("SPXW", day(9, 25)), expiry("SPXW", day(10, 2))];
    let atm = service.atm_quotes("SPX", &expiries).await.unwrap();
    assert!(atm.quotes.iter().all(|q| q.greeks_hint.is_none()));
    assert!(expiries
        .iter()
        .all(|e| atm.quotes.iter().any(|q| e.contains(&q.contract))));
    let mut sent: Vec<_> = fake.requests().into_iter().map(|r| r.raw_query).collect();
    sent.sort();
    assert_eq!(
        sent,
        [
            "symbol=SPXW&expiration=20260925&format=json",
            "symbol=SPXW&expiration=20261002&format=json"
        ]
    );
    assert_eq!(OptionQuoteSource::health(&*td), Health::Ready);
    let after = service.refresh_once().await.unwrap();
    assert_eq!(after.degraded, before.degraded);
}

/// The 30-day IV is an extra: failing (or working) it says nothing about the
/// provider, live or travelling, so a healthy book's next snapshot is clean.
#[tokio::test]
async fn a_failed_iv_request_leaves_the_provider_as_healthy_as_it_was() {
    let fake = FakeThetaTerminal::start().await;
    let td = theta(&fake, GreeksMode::Computed);
    let service = theta_service(&td, "SPX");
    service.set_universe(vec![c("SPX261016P7500")]);
    let before = service.refresh_once().await.unwrap();
    let expiries = [expiry("SPXW", day(9, 25))];

    for failure in [Failure::Status(500), Failure::EmptyResponse] {
        fake.fail(Endpoint::OptionSnapshotQuote, failure);
        let status = td.status();
        assert!(service.atm_quotes("SPX", &expiries).await.is_err());
        assert_eq!(*td.status(), *status);
        fake.clear_failures();
        let after = service.refresh_once().await.unwrap();
        assert_eq!(after.degraded, before.degraded);
    }

    // The other way round: a fault of the book's own quotes is not cleared.
    fake.fail_times(Endpoint::OptionSnapshotQuote, Failure::Status(500), 1);
    assert!(td.quotes(&[c("SPX261016P7500")]).await.is_err());
    let faulty = OptionQuoteSource::health(&*td);
    assert!(matches!(faulty, Health::Degraded(_)), "{faulty:?}");
    service.atm_quotes("SPX", &expiries).await.unwrap();
    assert_eq!(OptionQuoteSource::health(&*td), faulty);
    service.refresh_once().await.unwrap();

    // And travelling, through the history endpoints.
    let mut registry = ProviderRegistry::new();
    registry.history(td.clone());
    let chain = Arc::new(registry.history_chain_at(ny(8, 27, 11, 0)).unwrap());
    let snapshot = service.preview(&chain, Vec::new()).await.unwrap();
    service.enter_history(chain, snapshot, Vec::new());
    fake.fail(Endpoint::OptionAtTimeQuote, Failure::Status(500));
    let status = td.status();
    assert!(service.atm_quotes("SPX", &expiries).await.is_err());
    assert!(!fake.requests_to(Endpoint::OptionAtTimeQuote).is_empty());
    assert_eq!(*td.status(), *status);
}
