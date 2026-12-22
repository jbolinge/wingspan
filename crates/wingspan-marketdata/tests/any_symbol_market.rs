//! Any symbol, and XSP on its own data, through the market-data layer:
//!
//! * the service changes symbol in place — what the old one still had on the
//!   wire is discarded, its live snapshot is kept to come back to, and going
//!   back to Live after a switch never shows the symbol that was left;
//! * an XSP leg is quoted under its own symbol *and* as its SPXW proxy, and a
//!   provider without XSP quotes or an XSP level costs one sentence, never the
//!   leg and never a "not quoted" count;
//! * the disk cache keeps one file per symbol and reprices XSP on XSP's own
//!   curve and surface.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use tokio::sync::Notify;
use wingspan_core::contract::OptionContract;
use wingspan_core::market::{Health, MarketSnapshot, OptionQuote, UnderlyingQuote};
use wingspan_marketdata::clock::FixedClock;
use wingspan_marketdata::source::{ChainExpiry, OptionQuoteSource, SpotSource};
use wingspan_marketdata::{
    provider, CachedSnapshot, ChainScope, Clock, FallbackChain, FixtureConfig, FixtureSource,
    MarketDataError, MarketService, ProviderRegistry, RefreshConfig, Result, SnapshotRequest,
    UnderlyingSwitch,
};
use wingspan_pricing::forward::ForwardSource;
use wingspan_pricing::{Market, PricingParams};

const DOUBLE: &str = "double";

/// The demo market with a list of what it was asked, holes on request, and a
/// gate that parks a spot call.
#[derive(Debug)]
struct Double {
    inner: FixtureSource,
    no_xsp_level: AtomicBool,
    /// Contracts it has no quote for.
    unquoted: Mutex<BTreeSet<OptionContract>>,
    /// Refuse every XSP contract.
    no_xsp_quotes: AtomicBool,
    gated: AtomicBool,
    entered: Notify,
    release: Notify,
    spots: Mutex<Vec<String>>,
    quoted: Mutex<Vec<OptionContract>>,
    windows: Mutex<Vec<Option<(Decimal, Decimal)>>>,
    listings: Mutex<Vec<String>>,
}

impl Double {
    fn new(inner: FixtureSource) -> Arc<Self> {
        Arc::new(Self {
            inner,
            no_xsp_level: AtomicBool::new(false),
            unquoted: Mutex::default(),
            no_xsp_quotes: AtomicBool::new(false),
            gated: AtomicBool::new(false),
            entered: Notify::new(),
            release: Notify::new(),
            spots: Mutex::default(),
            quoted: Mutex::default(),
            windows: Mutex::default(),
            listings: Mutex::default(),
        })
    }
}

#[async_trait]
impl SpotSource for Double {
    fn name(&self) -> &'static str {
        DOUBLE
    }

    async fn spot(&self, underlying: &str) -> Result<UnderlyingQuote> {
        self.spots.lock().unwrap().push(underlying.to_string());
        if self.gated.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        if underlying == "XSP" && self.no_xsp_level.load(Ordering::SeqCst) {
            return Err(MarketDataError::NoData {
                provider: DOUBLE,
                detail: "XSP".into(),
            });
        }
        self.inner.spot(underlying).await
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
        self.quoted.lock().unwrap().extend_from_slice(contracts);
        let holes = self.unquoted.lock().unwrap().clone();
        let mut quotes = self.inner.quotes(contracts).await?;
        let no_xsp = self.no_xsp_quotes.load(Ordering::SeqCst);
        quotes.retain(|q| !holes.contains(&q.contract));
        quotes.retain(|q| !(no_xsp && q.contract.underlying == "XSP"));
        Ok(quotes)
    }

    fn health(&self) -> Health {
        Health::Ready
    }

    async fn expirations(&self, underlying: &str) -> Result<Vec<ChainExpiry>> {
        self.listings.lock().unwrap().push(underlying.to_string());
        self.inner.expirations(underlying).await
    }

    async fn chain(
        &self,
        underlying: &str,
        expiry: &ChainExpiry,
        window: Option<(Decimal, Decimal)>,
    ) -> Result<Vec<OptionQuote>> {
        self.windows.lock().unwrap().push(window);
        self.inner.chain(underlying, expiry, window).await
    }
}

/// Monday 2026-08-31, 12:00 New York.
fn present() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 8, 31, 16, 0, 0).unwrap()
}

fn fixed(at: DateTime<Utc>) -> Arc<dyn Clock> {
    Arc::new(FixedClock(at))
}

fn demo() -> FixtureSource {
    FixtureSource::demo()
        .with_clock(fixed(present()))
        .with_history_anchor(present())
}

fn c(code: &str) -> OptionContract {
    OptionContract::from_tos_code_any(code, 100).unwrap()
}

fn chain_over(source: &Arc<Double>) -> FallbackChain {
    let mut registry = ProviderRegistry::new();
    registry.both(source.clone());
    registry
        .chain(&[DOUBLE.to_string()], &[DOUBLE.to_string()])
        .with_clock(fixed(present()))
}

fn past(at: DateTime<Utc>) -> Arc<FallbackChain> {
    let mut registry = ProviderRegistry::new();
    registry.history(Arc::new(demo()));
    Arc::new(registry.history_chain_at(at).unwrap())
}

fn service(
    source: &Arc<Double>,
    dir: &tempfile::TempDir,
) -> (Arc<MarketService>, Arc<CachedSnapshot>) {
    let cache = Arc::new(CachedSnapshot::open(dir.path()).with_clock(fixed(present())));
    let service = MarketService::new(Arc::new(chain_over(source)), RefreshConfig::default())
        .with_cache(cache.clone())
        .with_clock(fixed(present()));
    service.set_universe(vec![c("SPX261016P7500")]);
    (Arc::new(service), cache)
}

fn acme_book() -> Vec<OptionContract> {
    vec![c("ACME261016P175"), c("ACME261016P165")]
}

/// A live switch the way the app makes one.
async fn switch_live(service: &MarketService, to: &str, book: Vec<OptionContract>) {
    let snapshot = match service.retained(to) {
        Some(kept) => (*kept).clone(),
        None => service
            .preview_underlying(&service.live_chain(), to, book.clone())
            .await
            .unwrap(),
    };
    service.switch_underlying(UnderlyingSwitch {
        underlying: to.into(),
        book,
        snapshot,
        history: None,
    });
}

fn unquoted_sentences(snapshot: &MarketSnapshot) -> Vec<&String> {
    let about = |d: &&String| d.contains("not quoted") || d.contains("XSP");
    snapshot.degraded.iter().filter(about).collect()
}

// ---- Changing symbol --------------------------------------------------

#[tokio::test]
async fn a_switch_there_and_back_serves_the_retained_snapshot_and_quotes_only_its_own_symbol() {
    let source = Double::new(demo());
    let dir = tempfile::tempdir().unwrap();
    let (service, cache) = service(&source, &dir);
    let spx = service.refresh_once().await.unwrap();
    service.set_extra_universe(vec![c("SPX261016C7800")]);
    service.expirations().await.unwrap();
    assert_eq!(service.underlying(), "SPX");
    assert!(service.retained("ACME").is_none());
    let mut rx = service.subscribe();
    rx.borrow_and_update();

    source.spots.lock().unwrap().clear();
    source.quoted.lock().unwrap().clear();
    let preview = service
        .preview_underlying(&service.live_chain(), "ACME", acme_book())
        .await
        .unwrap();
    // A preview publishes nothing and is about ACME alone.
    assert_eq!(service.current().unwrap(), spx);
    assert_eq!(service.underlying(), "SPX");
    assert_eq!(*source.spots.lock().unwrap(), vec!["ACME"]);
    assert!(source
        .quoted
        .lock()
        .unwrap()
        .iter()
        .all(|q| q.underlying == "ACME"));
    assert_eq!(preview.spot.last, dec!(187.5));
    assert_eq!(preview.forwards.len(), 1, "a candidate pair calibrated it");
    assert!(
        unquoted_sentences(&preview).is_empty(),
        "{:?}",
        preview.degraded
    );

    let epoch = service.epoch();
    service.switch_underlying(UnderlyingSwitch {
        underlying: "ACME".into(),
        book: acme_book(),
        snapshot: preview.clone(),
        history: None,
    });
    assert_eq!(service.epoch(), epoch + 1);
    assert_eq!(service.underlying(), "ACME");
    assert_eq!(*service.current().unwrap(), preview);
    assert_eq!(*rx.borrow_and_update().clone().unwrap(), preview);
    assert!(service.extra_universe().is_empty(), "the model was SPX's");
    assert_eq!(service.request().underlying, "ACME");
    assert_eq!(service.request().contracts.len(), 2);
    assert_eq!(cache.selected(), "ACME");
    // The listing is ACME's, not the one cached for SPX.
    let listing = service.expirations().await.unwrap();
    assert!(listing.expirations.iter().all(|e| e.root == "ACME"));

    // Each symbol persists to its own file.
    let refreshed = service.refresh_once().await.unwrap();
    assert_eq!(refreshed.spot.symbol, "ACME");
    let on_disk = |name: &str| -> MarketSnapshot {
        serde_json::from_slice(&std::fs::read(dir.path().join(name)).unwrap()).unwrap()
    };
    assert_eq!(on_disk("snapshot.json").spot.symbol, "SPX");
    assert_eq!(on_disk("snapshot-ACME.json").spot.symbol, "ACME");

    // Back: the very snapshot SPX was left with, with no fetch.
    assert_eq!(service.retained("SPX").unwrap(), spx);
    let asked = source.spots.lock().unwrap().len();
    switch_live(&service, "SPX", vec![c("SPX261016P7500")]).await;
    assert_eq!(source.spots.lock().unwrap().len(), asked);
    assert_eq!(service.current().unwrap(), spx);
    assert_eq!(service.retained("ACME").unwrap(), refreshed);
}

#[tokio::test]
async fn a_symbol_nobody_has_is_refused_and_nothing_changes() {
    let source = Double::new(demo());
    let dir = tempfile::tempdir().unwrap();
    let (service, _) = service(&source, &dir);
    let before = service.refresh_once().await.unwrap();
    let err = service
        .preview_underlying(&service.live_chain(), "ZZZZ", Vec::new())
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("the demo has prices for SPX, XSP and ACME only"),
        "{err}"
    );
    assert_eq!(service.current().unwrap(), before);
    assert_eq!(service.epoch(), 0);
    assert!(service.last_error().is_none());
    assert!(!dir.path().join("snapshot-ZZZZ.json").exists());
}

#[tokio::test]
async fn a_refresh_that_straddles_a_symbol_switch_is_discarded() {
    let source = Double::new(demo());
    let dir = tempfile::tempdir().unwrap();
    let (service, _) = service(&source, &dir);
    source.gated.store(true, Ordering::SeqCst);
    let refreshing = tokio::spawn({
        let service = service.clone();
        async move { service.refresh_once().await }
    });
    source.entered.notified().await;
    switch_live(&service, "ACME", acme_book()).await;
    let acme = service.current().unwrap();
    source.release.notify_one();
    assert_eq!(refreshing.await.unwrap().unwrap(), acme);
    assert_eq!(service.current().unwrap(), acme);
    assert!(service.last_error().is_none());
    assert!(
        !dir.path().join("snapshot.json").exists(),
        "the SPX answer was not persisted"
    );
}

#[tokio::test]
async fn a_switch_while_travelling_keeps_the_instant_and_live_is_never_the_old_symbol() {
    let source = Double::new(demo());
    let dir = tempfile::tempdir().unwrap();
    let (service, _) = service(&source, &dir);
    let spx_live = service.refresh_once().await.unwrap();

    let at = Utc.with_ymd_and_hms(2026, 8, 27, 15, 0, 0).unwrap();
    let chain = past(at);
    let book = vec![c("SPX261016P7500")];
    let spx_then = service.preview(&chain, book.clone()).await.unwrap();
    service.enter_history(chain.clone(), spx_then, book.clone());
    assert_eq!(service.retained("SPX").unwrap(), spx_live, "live only");

    let travel_to = |symbol: &'static str, book: Vec<OptionContract>| {
        let (service, chain) = (service.clone(), chain.clone());
        async move {
            let snapshot = service
                .preview_underlying(&chain, symbol, book.clone())
                .await
                .unwrap();
            service.switch_underlying(UnderlyingSwitch {
                underlying: symbol.into(),
                book,
                snapshot,
                history: Some(chain),
            });
        }
    };
    travel_to("ACME", acme_book()).await;
    let (current, instant) = service.current_as_of().unwrap();
    assert_eq!((current.spot.symbol.as_str(), instant), ("ACME", Some(at)));
    assert!(
        service.retained("ACME").is_none(),
        "a past snapshot is not live"
    );
    assert_eq!(service.retained("SPX").unwrap(), spx_live);

    // Live on ACME: nothing rather than SPX, then ACME's own market.
    service.leave_history();
    assert!(service.current().is_none());
    assert_eq!(service.refresh_once().await.unwrap().spot.symbol, "ACME");

    // There and back while travelling: SPX's live snapshot is still waiting.
    switch_live(&service, "SPX", book.clone()).await;
    let spx_then = service.preview(&chain, book.clone()).await.unwrap();
    service.enter_history(chain.clone(), spx_then, book.clone());
    travel_to("ACME", acme_book()).await;
    travel_to("SPX", book).await;
    service.leave_history();
    assert_eq!(service.current().unwrap(), spx_live);
}

#[tokio::test]
async fn a_service_configured_on_a_stock_is_seeded_from_that_stocks_file() {
    let source = Double::new(demo());
    let dir = tempfile::tempdir().unwrap();
    {
        let (service, _) = service(&source, &dir);
        service.refresh_once().await.unwrap();
        switch_live(&service, "ACME", acme_book()).await;
        service.refresh_once().await.unwrap();
    }
    let service = MarketService::new(
        Arc::new(chain_over(&source)),
        RefreshConfig {
            underlying: "ACME".into(),
            ..RefreshConfig::default()
        },
    )
    .with_cache(Arc::new(CachedSnapshot::open(dir.path())));
    let seeded = service.current().unwrap();
    assert_eq!(seeded.spot.symbol, "ACME");
    assert_eq!(seeded.spot_source, provider::CACHE);
}

// ---- XSP on its own data ----------------------------------------------

#[tokio::test]
async fn an_xsp_leg_is_fetched_as_itself_with_its_proxy_and_its_own_level() {
    let source = Double::new(demo());
    let dir = tempfile::tempdir().unwrap();
    let (service, _) = service(&source, &dir);
    service.set_universe(vec![c("SPX261016P7500"), c("XSP261016P750")]);
    let snapshot = service.refresh_once().await.unwrap();

    let marks = |code: &str| {
        let contract = c(code);
        let quote = snapshot.quotes.iter().find(|q| q.contract == contract);
        quote.and_then(|q| q.mark).unwrap()
    };
    assert_ne!(
        marks("XSP261016P750") * Decimal::TEN,
        marks("SPXW261016P7500")
    );
    assert_eq!(snapshot.product_spots.len(), 1);
    assert_eq!(snapshot.product_spots[0].symbol, "XSP");
    assert_eq!(snapshot.product_spots[0].last, dec!(775.03));
    assert!(
        unquoted_sentences(&snapshot).is_empty(),
        "{:?}",
        snapshot.degraded
    );
    // Its own ATM pair came along, so its forward is its own.
    let market = Market::from_snapshot(&snapshot, PricingParams::default()).unwrap();
    let own = &market.products["XSP"];
    let expiry = c("XSP261016P750").expiry;
    assert_eq!(own.forwards.source(expiry), ForwardSource::Parity);
    assert!(market
        .valuation()
        .own_product(&c("XSP261016P750"))
        .is_some());
    // The book's forwards are SPX's.
    assert!((snapshot.forwards[&expiry] / 7750.0 - 1.0).abs() < 0.02);
}

/// What an SPX book asks for, and says, is what it was before XSP had data.
#[tokio::test]
async fn an_spx_book_sends_no_xsp_symbol_and_counts_as_before() {
    let source = Double::new(demo());
    source.unquoted.lock().unwrap().insert(c("SPX261016P7500"));
    let snapshot = chain_over(&source)
        .snapshot(&SnapshotRequest::new(
            "SPX",
            vec![c("SPX261016P7500"), c("SPX261016C8000")],
        ))
        .await
        .unwrap();
    assert_eq!(*source.spots.lock().unwrap(), vec!["SPX"]);
    let quoted = source.quoted.lock().unwrap().clone();
    assert_eq!(quoted.len(), 4, "the legs and one 25-point pair");
    assert!(quoted.iter().all(|q| q.underlying == "SPX"));
    assert_eq!(
        unquoted_sentences(&snapshot),
        vec!["double: 1 of 4 contracts were not quoted"]
    );
    assert!(snapshot.product_spots.is_empty());
}

#[tokio::test]
async fn missing_xsp_quotes_and_level_cost_one_sentence_each_and_never_a_count() {
    let source = Double::new(demo());
    let dir = tempfile::tempdir().unwrap();
    let (service, _) = service(&source, &dir);
    // The third is long settled: it is priced off nothing, so not counted.
    service.set_universe(vec![
        c("XSP261016P750"),
        c("XSP261016P700"),
        c("XSP260821P700"),
    ]);

    source.unquoted.lock().unwrap().insert(c("XSP261016P700"));
    let partial = service.refresh_once().await.unwrap();
    assert_eq!(
        unquoted_sentences(&partial),
        vec!["1 of 2 XSP contracts priced from SPXW ÷ 10 (no XSP quote from double)"]
    );
    let market = Market::from_snapshot(&partial, PricingParams::default()).unwrap();
    assert!(market
        .valuation()
        .own_product(&c("XSP261016P750"))
        .is_some());
    assert!(market
        .valuation()
        .own_product(&c("XSP261016P700"))
        .is_none());

    source.no_xsp_quotes.store(true, Ordering::SeqCst);
    source.no_xsp_level.store(true, Ordering::SeqCst);
    let none = service.refresh_once().await.unwrap();
    assert_eq!(
        unquoted_sentences(&none),
        vec![
            "XSP priced from SPX (no XSP quotes from double)",
            "XSP level taken as SPX ÷ 10 (no XSP level from double)",
        ]
    );
    assert!(none.product_spots.is_empty());
    assert!(none
        .quotes
        .iter()
        .any(|q| q.contract == c("SPXW261016P7000")));
}

/// Another rung's XSP level may be a delayed one: it never stands beside the
/// SPX of the rung that has none, and is not even asked for.
#[tokio::test]
async fn an_xsp_level_comes_from_the_rung_that_served_spx_or_not_at_all() {
    let source = Double::new(demo());
    source.no_xsp_level.store(true, Ordering::SeqCst);
    let mut registry = ProviderRegistry::new();
    registry.both(source.clone()).spot(Arc::new(demo()));
    let chain = registry
        .chain(
            &[DOUBLE.to_string(), provider::FIXTURE.to_string()],
            &[DOUBLE.to_string()],
        )
        .with_clock(fixed(present()));
    assert!(chain.spot_names().contains(&provider::FIXTURE));
    let snapshot = chain
        .snapshot(&SnapshotRequest::new("SPX", vec![c("XSP261016P750")]))
        .await
        .unwrap();
    assert_eq!(snapshot.spot_source, DOUBLE);
    assert!(snapshot.product_spots.is_empty());
    assert!(snapshot
        .degraded
        .contains(&"XSP level taken as SPX ÷ 10 (no XSP level from double)".to_string()));
}

/// A provider that answers every symbol with the index's level is not
/// believed about XSP.
#[tokio::test]
async fn a_level_nowhere_near_a_tenth_of_spx_is_not_taken_for_xsps() {
    let wrong = FixtureConfig {
        spot: 7750.0,
        ..FixtureConfig::xsp()
    };
    let source = Double::new(
        FixtureSource::default()
            .with_symbol(wrong)
            .with_clock(fixed(present())),
    );
    let snapshot = chain_over(&source)
        .snapshot(&SnapshotRequest::new("SPX", vec![c("XSP261016P750")]))
        .await
        .unwrap();
    assert!(snapshot.product_spots.is_empty());
    assert!(snapshot
        .degraded
        .iter()
        .any(|d| d.starts_with("XSP level taken as SPX ÷ 10")));
}

#[tokio::test]
async fn xsp_and_spx_listings_and_chains_are_kept_apart() {
    let source = Double::new(demo());
    let dir = tempfile::tempdir().unwrap();
    let (service, _) = service(&source, &dir);
    service.set_universe(vec![c("XSP261016P750"), c("XSP261016P500")]);
    service.refresh_once().await.unwrap();

    let spx = service.expirations().await.unwrap();
    let xsp = service.expirations_of("XSP").await.unwrap();
    assert!(xsp.expirations.iter().all(|e| e.root == "XSP"));
    assert_eq!(service.expirations().await.unwrap(), spx);
    assert_eq!(service.expirations_of("XSP").await.unwrap(), xsp);
    assert_eq!(*source.listings.lock().unwrap(), vec!["SPX", "XSP"]);

    let date = NaiveDate::from_ymd_opt(2026, 10, 16).unwrap();
    let expiry = xsp.find(date, "XSP").unwrap();
    let chain = service
        .chain_of("XSP", expiry, ChainScope::Near)
        .await
        .unwrap();
    assert!(chain.quotes.iter().all(|q| q.contract.underlying == "XSP"));
    // Windowed around XSP's own level, widened to the held 500 strike.
    let (low, high) = source.windows.lock().unwrap()[0].unwrap();
    assert_eq!((low, high), (dec!(500), dec!(775.03) * dec!(1.2)));
    // The proxies widen the SPXW chain the same way.
    let weekly = spx.find(date, "SPXW").unwrap();
    service.chain(weekly, ChainScope::Near).await.unwrap();
    let (low, _) = source.windows.lock().unwrap()[1].unwrap();
    assert_eq!(low, dec!(5000));
}

// ---- The cache --------------------------------------------------------

/// Cached two hours ago at 7700, served at a live 7750: an XSP quote moves on
/// XSP's own curve and vol, and re-solves to the vol it was cached at.
#[tokio::test]
async fn a_cached_xsp_quote_is_repriced_on_xsps_own_market() {
    let xsp_put = c("XSP261016P750");
    let dir = tempfile::tempdir().unwrap();
    let at_7700 = FixtureSource::new(FixtureConfig {
        spot: 7700.0,
        ..FixtureConfig::default()
    })
    .with_symbol(FixtureConfig {
        spot: 770.03,
        ..FixtureConfig::xsp()
    })
    .with_clock(fixed(present()));
    let source = Double::new(at_7700);
    let stored = {
        let (service, _) = service(&source, &dir);
        service.set_universe(vec![xsp_put.clone()]);
        service.refresh_once().await.unwrap()
    };
    let params = PricingParams::default();
    let then = Market::from_snapshot(&stored, params.clone()).unwrap();
    let iv = then.products["XSP"].surface.iv(&xsp_put).unwrap();
    let proxy_iv = then.surface.iv(&xsp_put.proxy_contract()).unwrap();
    assert!((iv - proxy_iv).abs() > 1e-3, "the two surfaces differ");

    let now = present() + chrono::Duration::hours(2);
    let mut registry = ProviderRegistry::new();
    registry.spot(Arc::new(demo())).options(Arc::new(
        CachedSnapshot::open(dir.path()).with_clock(fixed(now)),
    ));
    let served = registry
        .chain(
            &[provider::FIXTURE.to_string()],
            &[provider::CACHE.to_string()],
        )
        .with_clock(fixed(now))
        .snapshot(&SnapshotRequest::new(
            "SPX",
            vec![xsp_put.clone(), xsp_put.proxy_contract()],
        ))
        .await
        .unwrap();
    let mark = |s: &MarketSnapshot| {
        let quote = s.quotes.iter().find(|q| q.contract == xsp_put).unwrap();
        quote.mark.unwrap().to_f64().unwrap()
    };
    assert!(
        mark(&served) < mark(&stored),
        "a put falls with the index up"
    );
    assert!(
        mark(&served) > 0.8 * mark(&stored),
        "at a tenth, not at 7750"
    );
    let engine = Market::from_snapshot(&served, params).unwrap();
    let re_solved = engine.products["XSP"].surface.iv(&xsp_put).unwrap();
    assert!((re_solved - iv).abs() < 5e-4, "{iv} vs {re_solved}");
}
