//! The Theta Data chain against a `wiremock` server: the expiration listing
//! (two roots, the past filtered out, settlement from the root, the kind
//! from the weekday) and one expiry's chain (whole-expiry quotes plus the
//! best-effort volume and open interest, which never fail it).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{json, Value};
use wingspan_core::contract::{OptionContract, Right, Settlement};
use wingspan_core::market::Health;
use wingspan_marketdata::{
    ChainExpiry, Clock, Endpoint, ExpiryKind, GreeksMode, MarketDataError, OptionQuoteSource,
    ThetaData, ThetaDataConfig,
};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

/// Tuesday 2026-09-01 10:15 New York.
fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 9, 1, 14, 15, 0).unwrap()
}

fn day(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

#[derive(Debug)]
struct MovableClock(Mutex<DateTime<Utc>>);

impl Clock for MovableClock {
    fn now(&self) -> DateTime<Utc> {
        *self.0.lock().unwrap()
    }
}

type Handler = dyn Fn(&Request) -> ResponseTemplate + Send + Sync;

struct Router(Arc<Handler>);

impl Respond for Router {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        (self.0)(request)
    }
}

async fn serve(
    handler: impl Fn(&Request) -> ResponseTemplate + Send + Sync + 'static,
) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(Router(Arc::new(handler)))
        .mount(&server)
        .await;
    server
}

fn config(server: &MockServer) -> ThetaDataConfig {
    ThetaDataConfig::default()
        .with_base_url(format!("{}/v3/", server.uri()))
        .with_retries(1, Duration::from_millis(1), Duration::from_millis(2))
}

fn client(server: &MockServer) -> ThetaData {
    ThetaData::with_clock(config(server), Arc::new(MovableClock(Mutex::new(now()))))
}

fn path_of(request: &Request) -> &str {
    request.url.path().strip_prefix("/v3").unwrap_or("")
}

fn param(request: &Request, key: &str) -> String {
    request
        .url
        .query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default()
}

fn json(body: &Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.to_string().into_bytes(), "application/json")
}

fn text(status: u16, body: &str) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_raw(body.as_bytes().to_vec(), "text/plain")
}

async fn queries_to(server: &MockServer, endpoint: Endpoint) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == format!("/v3{}", endpoint.path()))
        .map(|r| r.url.query().unwrap_or("").to_string())
        .collect()
}

// ------------------------------------------------------------- listing

fn listing(symbol: &str) -> Value {
    let dates: &[&str] = match symbol {
        "SPX" => &["2026-08-21", "2026-09-18", "2026-10-16"],
        "SPXW" => &[
            "2026-08-31",
            "2026-09-01",
            "2026-09-02",
            "2026-09-04",
            "2026-09-18",
            "2026-09-30",
            // Listed twice, as a terminal might.
            "2026-09-30",
        ],
        _ => &[],
    };
    json!({"response": dates.iter().map(|d| json!({"symbol": symbol, "expiration": d})).collect::<Vec<_>>()})
}

#[tokio::test]
async fn expirations_list_both_roots_from_today_with_settlement_and_kind() {
    let server = serve(|r| match path_of(r) {
        "/option/list/expirations" => json(&listing(&param(r, "symbol"))),
        _ => text(404, "NO_IMPL"),
    })
    .await;
    let theta = client(&server);
    let listed = theta.expirations("SPX").await.unwrap();
    let mut queries = queries_to(&server, Endpoint::OptionListExpirations).await;
    queries.sort();
    assert_eq!(
        queries,
        vec!["symbol=SPX&format=json", "symbol=SPXW&format=json"]
    );
    let entry = |y, m, d, root: &str, settlement, kind| ChainExpiry {
        expiry: day(y, m, d),
        root: root.to_string(),
        settlement,
        kind,
    };
    assert_eq!(
        listed,
        vec![
            // Today is listed (a 0DTE); yesterday and the August monthly are not.
            entry(2026, 9, 1, "SPXW", Settlement::Pm, ExpiryKind::Daily),
            entry(2026, 9, 2, "SPXW", Settlement::Pm, ExpiryKind::Daily),
            entry(2026, 9, 4, "SPXW", Settlement::Pm, ExpiryKind::Weekly),
            // A third Friday: the AM monthly first, then the PM weekly.
            entry(2026, 9, 18, "SPX", Settlement::Am, ExpiryKind::Monthly),
            entry(2026, 9, 18, "SPXW", Settlement::Pm, ExpiryKind::Weekly),
            entry(2026, 9, 30, "SPXW", Settlement::Pm, ExpiryKind::Daily),
            entry(2026, 10, 16, "SPX", Settlement::Am, ExpiryKind::Monthly),
        ]
    );
    assert_eq!(OptionQuoteSource::health(&theta), Health::Ready);
}

#[tokio::test]
async fn an_empty_listing_is_no_data_and_a_failed_root_fails_it() {
    let server = serve(|r| match param(r, "symbol").as_str() {
        "SPX" => json(&json!({"response": [{"symbol": "SPX", "expiration": "2012-06-16"}]})),
        _ => text(472, "NO_DATA"),
    })
    .await;
    let err = client(&server).expirations("SPX").await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "thetadata has no data for any SPX expiration"
    );

    let server = serve(|r| match param(r, "symbol").as_str() {
        "SPX" => json(&listing("SPX")),
        _ => text(474, "DISCONNECTED"),
    })
    .await;
    let theta = client(&server);
    let err = theta.expirations("SPX").await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "thetadata returned HTTP 474: Theta Terminal has lost its connection to Theta Data"
    );
    assert!(matches!(
        OptionQuoteSource::health(&theta),
        Health::Degraded(_)
    ));
}

/// XSP has a root of its own; it used to be the one underlying the terminal
/// was never asked about.
#[tokio::test]
async fn xsp_chains_are_asked_under_the_xsp_root_alone() {
    let server = serve(|r| match (path_of(r), param(r, "symbol").as_str()) {
        ("/option/list/expirations", "XSP") => json(&json!({"response": [
            {"symbol": "XSP", "expiration": "2026-08-31"},
            {"symbol": "XSP", "expiration": "2026-09-08"},
            {"symbol": "XSP", "expiration": "2026-09-11"},
            {"symbol": "XSP", "expiration": "2026-09-18"}
        ]})),
        _ => text(472, "NO_DATA"),
    })
    .await;
    let theta = client(&server);
    let listed = theta.expirations("XSP").await.unwrap();
    let seen: Vec<_> = listed
        .iter()
        .map(|e| (e.expiry, e.root.as_str(), e.settlement, e.kind))
        .collect();
    assert_eq!(
        seen,
        [
            (day(2026, 9, 8), "XSP", Settlement::Pm, ExpiryKind::Daily),
            (day(2026, 9, 11), "XSP", Settlement::Pm, ExpiryKind::Weekly),
            (day(2026, 9, 18), "XSP", Settlement::Pm, ExpiryKind::Monthly),
        ]
    );
    let err = theta.chain("XSP", &listed[2], None).await.unwrap_err();
    assert_eq!(err.to_string(), "thetadata has no data for XSP 2026-09-18");
    for request in server.received_requests().await.unwrap() {
        assert_eq!(param(&request, "symbol"), "XSP", "{}", request.url);
    }
    // A root that is not XSP's own is refused before anything is sent.
    let sent = server.received_requests().await.unwrap().len();
    let mut spxw = listed[2].clone();
    spxw.root = "SPXW".into();
    assert!(theta.chain("XSP", &spxw, None).await.is_err());
    assert_eq!(server.received_requests().await.unwrap().len(), sent);
}

// --------------------------------------------------------------- chain

fn sep18() -> ChainExpiry {
    ChainExpiry {
        expiry: day(2026, 9, 18),
        root: "SPXW".into(),
        settlement: Settlement::Pm,
        kind: ExpiryKind::Weekly,
    }
}

fn entry(strike: f64, right: &str, data: Value) -> Value {
    json!({"contract": {"symbol": "SPXW", "expiration": "2026-09-18", "strike": strike, "right": right},
           "data": Value::Array(vec![data])})
}

fn chain_quotes() -> Value {
    let q = |bid: f64, ask: f64| {
        json!({"bid": bid, "ask": ask, "bid_size": 3, "ask_size": 4,
                                       "timestamp": "2026-09-01T10:14:59.805"})
    };
    json!({"response": [
        entry(6425.0, "PUT", q(25.0, 25.6)),
        entry(6400.0, "CALL", q(30.1, 30.7)),
        entry(6400.0, "PUT", q(12.3, 12.7)),
        entry(6402.5, "PUT", q(13.0, 13.4)),
        // Another expiry in the same answer is not this chain's.
        {"contract": {"symbol": "SPXW", "expiration": "2026-09-25", "strike": 6400.0, "right": "PUT"},
         "data": [q(20.0, 20.4)]},
    ]})
}

fn chain_ohlc() -> Value {
    let bar = |volume: u64, close: f64| {
        json!({"open": 1.0, "high": 2.0, "low": 0.5, "close": close,
        "volume": volume, "count": 3, "timestamp": "2026-09-01T10:10:31.03"})
    };
    json!({"response": [
        entry(6400.0, "PUT", bar(202, 12.45)),
        // No trades today: a close of 0 is not a last price.
        entry(6400.0, "CALL", bar(0, 0.0)),
        entry(6425.0, "PUT", bar(17, 25.2)),
    ]})
}

fn chain_oi() -> Value {
    let oi = |n: u64| json!({"open_interest": n, "timestamp": "2026-09-01T06:30:13"});
    json!({"response": [
        entry(6400.0, "PUT", oi(8066)),
        entry(6425.0, "PUT", oi(101)),
    ]})
}

fn contract(strike: Decimal, right: Right) -> OptionContract {
    OptionContract {
        underlying: "SPX".into(),
        root: "SPXW".into(),
        expiry: day(2026, 9, 18),
        settlement: Settlement::Pm,
        strike,
        right,
        multiplier: 100,
    }
}

#[tokio::test]
async fn a_chain_is_the_whole_expiry_with_volume_and_open_interest() {
    let server = serve(|r| match path_of(r) {
        "/option/snapshot/quote" => json(&chain_quotes()),
        "/option/snapshot/ohlc" => json(&chain_ohlc()),
        "/option/snapshot/open_interest" => json(&chain_oi()),
        _ => text(404, "NO_IMPL"),
    })
    .await;
    let theta = client(&server);
    // The window is ignored: one request answers the whole expiry.
    let quotes = theta
        .chain("SPX", &sep18(), Some((dec!(6410), dec!(6420))))
        .await
        .unwrap();
    for endpoint in [
        Endpoint::OptionSnapshotQuote,
        Endpoint::OptionSnapshotOhlc,
        Endpoint::OptionSnapshotOpenInterest,
    ] {
        assert_eq!(
            queries_to(&server, endpoint).await,
            vec!["symbol=SPXW&expiration=20260918&format=json"],
            "{endpoint:?}"
        );
    }
    let contracts: Vec<_> = quotes.iter().map(|q| q.contract.clone()).collect();
    assert_eq!(
        contracts,
        vec![
            contract(dec!(6400), Right::Call),
            contract(dec!(6400), Right::Put),
            contract(dec!(6402.5), Right::Put),
            contract(dec!(6425), Right::Put),
        ],
        "sorted by contract, only this expiry"
    );
    let put = &quotes[1];
    assert_eq!(
        (put.bid, put.ask, put.mark),
        (Some(dec!(12.3)), Some(dec!(12.7)), Some(dec!(12.5)))
    );
    assert_eq!(put.volume, Some(202));
    assert_eq!(
        put.last,
        Some(dec!(12.45)),
        "the day's close when it traded"
    );
    assert_eq!(put.open_interest, Some(8066));
    assert_eq!(put.as_of.to_rfc3339(), "2026-09-01T14:14:59.805+00:00");
    assert_eq!(put.iv_hint, None);
    assert_eq!(put.greeks_hint, None);
    let call = &quotes[0];
    assert_eq!(call.volume, Some(0));
    assert_eq!(call.last, None, "no trade, no last");
    assert_eq!(call.open_interest, None);
    let half = &quotes[2];
    assert_eq!((half.volume, half.open_interest), (None, None));
    assert!(server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .all(|r| !r.url.path().contains("greeks")));
}

#[tokio::test]
async fn the_extras_failing_never_fail_the_chain() {
    for (ohlc, oi) in [
        (text(500, "boom"), text(471, "PERMISSION")),
        (text(472, "NO_DATA"), json(&json!({"response": []}))),
        (
            ResponseTemplate::new(200).set_body_raw(b"a,b\r\n1,2\r\n".to_vec(), "text/csv"),
            json(&chain_oi()).set_delay(Duration::from_millis(400)),
        ),
    ] {
        let server = serve(move |r| match path_of(r) {
            "/option/snapshot/quote" => json(&chain_quotes()),
            "/option/snapshot/ohlc" => ohlc.clone(),
            "/option/snapshot/open_interest" => oi.clone(),
            _ => text(404, "NO_IMPL"),
        })
        .await;
        let theta = ThetaData::with_clock(
            config(&server).with_timeouts(Duration::from_millis(200), Duration::from_secs(5)),
            Arc::new(MovableClock(Mutex::new(now()))),
        );
        let quotes = theta.chain("SPX", &sep18(), None).await.unwrap();
        assert_eq!(quotes.len(), 4);
        assert!(quotes
            .iter()
            .all(|q| q.volume.is_none() && q.open_interest.is_none()));
        assert_eq!(OptionQuoteSource::health(&theta), Health::Ready);
    }
}

#[tokio::test]
async fn open_interest_is_asked_once_per_market_day() {
    let server = serve(|r| match path_of(r) {
        "/option/snapshot/quote" => json(&chain_quotes()),
        "/option/snapshot/ohlc" => json(&chain_ohlc()),
        "/option/snapshot/open_interest" => json(&chain_oi()),
        _ => text(404, "NO_IMPL"),
    })
    .await;
    let clock = Arc::new(MovableClock(Mutex::new(now())));
    let theta = ThetaData::with_clock(config(&server), clock.clone());
    for _ in 0..3 {
        let quotes = theta.chain("SPX", &sep18(), None).await.unwrap();
        assert_eq!(quotes[1].open_interest, Some(8066));
    }
    assert_eq!(
        queries_to(&server, Endpoint::OptionSnapshotOpenInterest)
            .await
            .len(),
        1
    );
    assert_eq!(
        queries_to(&server, Endpoint::OptionSnapshotQuote)
            .await
            .len(),
        3
    );
    assert_eq!(
        queries_to(&server, Endpoint::OptionSnapshotOhlc)
            .await
            .len(),
        3
    );
    // Late the same New York evening is still the same market day...
    *clock.0.lock().unwrap() = Utc.with_ymd_and_hms(2026, 9, 2, 3, 0, 0).unwrap();
    theta.chain("SPX", &sep18(), None).await.unwrap();
    assert_eq!(
        queries_to(&server, Endpoint::OptionSnapshotOpenInterest)
            .await
            .len(),
        1
    );
    // ...the next morning is not.
    *clock.0.lock().unwrap() = Utc.with_ymd_and_hms(2026, 9, 2, 13, 0, 0).unwrap();
    theta.chain("SPX", &sep18(), None).await.unwrap();
    assert_eq!(
        queries_to(&server, Endpoint::OptionSnapshotOpenInterest)
            .await
            .len(),
        2
    );
}

#[tokio::test]
async fn a_failed_open_interest_is_asked_again_next_time() {
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let failing = fail.clone();
    let server = serve(move |r| match path_of(r) {
        "/option/snapshot/quote" => json(&chain_quotes()),
        "/option/snapshot/open_interest" if failing.load(std::sync::atomic::Ordering::SeqCst) => {
            text(500, "boom")
        }
        "/option/snapshot/open_interest" => json(&chain_oi()),
        _ => text(472, "NO_DATA"),
    })
    .await;
    let theta = client(&server);
    let quotes = theta.chain("SPX", &sep18(), None).await.unwrap();
    assert!(quotes.iter().all(|q| q.open_interest.is_none()));
    fail.store(false, std::sync::atomic::Ordering::SeqCst);
    let quotes = theta.chain("SPX", &sep18(), None).await.unwrap();
    assert_eq!(quotes[1].open_interest, Some(8066));
    assert_eq!(
        queries_to(&server, Endpoint::OptionSnapshotOpenInterest)
            .await
            .len(),
        2
    );
}

#[tokio::test]
async fn an_empty_chain_is_no_data_and_a_failed_quote_request_fails_it() {
    let server = serve(|_| text(472, "NO_DATA")).await;
    let theta = client(&server);
    let err = theta.chain("SPX", &sep18(), None).await.unwrap_err();
    assert_eq!(err.to_string(), "thetadata has no data for SPXW 2026-09-18");

    let server = serve(|r| match path_of(r) {
        "/option/snapshot/quote" => text(471, "PERMISSION"),
        _ => json(&chain_oi()),
    })
    .await;
    let err = client(&server)
        .chain("SPX", &sep18(), None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, MarketDataError::Http { status: 471, .. }),
        "{err}"
    );

    // A root that is not the underlying's is not asked at all.
    let server = serve(|_| json(&chain_quotes())).await;
    let mut other = sep18();
    other.root = "SPXQ".into();
    let err = client(&server)
        .chain("SPX", &other, None)
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "thetadata has no data for SPXQ 2026-09-18");
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn the_chain_carries_theta_data_greeks_in_thetadata_mode() {
    let server = serve(|r| match path_of(r) {
        "/option/snapshot/quote" => json(&chain_quotes()),
        "/option/snapshot/greeks/all" => text(471, "PERMISSION"),
        "/option/snapshot/greeks/first_order" => json(&json!({"response": [
            entry(6400.0, "PUT", json!({"delta": -0.48, "theta": -2.1, "vega": 520.0,
                "implied_vol": 0.17, "iv_error": 0.0, "timestamp": "2026-09-01T10:14:59"}))
        ]})),
        _ => text(472, "NO_DATA"),
    })
    .await;
    let theta = ThetaData::with_clock(
        config(&server).with_greeks(GreeksMode::ThetaData),
        Arc::new(MovableClock(Mutex::new(now()))),
    );
    let quotes = theta.chain("SPX", &sep18(), None).await.unwrap();
    let hint = quotes[1]
        .greeks_hint
        .expect("the 6400 put has Theta Data greeks");
    assert_eq!(hint.delta, Some(-0.48));
    assert_eq!(hint.gamma, None);
    assert_eq!(hint.vega, Some(5.2));
    assert!(quotes[0].greeks_hint.is_none());
    assert_eq!(
        queries_to(&server, Endpoint::OptionSnapshotGreeksFirstOrder).await,
        vec!["symbol=SPXW&expiration=20260918&format=json"]
    );
}

/// On a third Friday the AM monthly expires at the open and the vendor has
/// no data for it that day, so it is not offered — the PM weekly is.
#[tokio::test]
async fn an_am_monthly_is_not_listed_on_its_own_expiry_date() {
    let server = serve(|r| match path_of(r) {
        "/option/list/expirations" => json(&listing(&param(r, "symbol"))),
        _ => text(404, "NO_IMPL"),
    })
    .await;
    // Friday 2026-09-18, 10:00 New York: the September monthly's own day.
    let friday = Utc.with_ymd_and_hms(2026, 9, 18, 14, 0, 0).unwrap();
    let theta = ThetaData::with_clock(config(&server), Arc::new(MovableClock(Mutex::new(friday))));
    let listed = theta.expirations("SPX").await.unwrap();
    let on_the_day: Vec<_> = listed
        .iter()
        .filter(|e| e.expiry == day(2026, 9, 18))
        .map(|e| (e.root.as_str(), e.settlement))
        .collect();
    assert_eq!(on_the_day, vec![("SPXW", Settlement::Pm)]);
    assert!(listed
        .iter()
        .any(|e| e.root == "SPX" && e.expiry == day(2026, 10, 16)));
}

/// The market day rolls at midnight, the OI report lands at ~06:30: a chain
/// opened before it gets yesterday's report, which must not stand all day.
#[tokio::test]
async fn open_interest_fetched_before_the_morning_report_is_asked_again_after_it() {
    let reported = Arc::new(Mutex::new("2026-08-31T06:30:13".to_string()));
    let stamp = reported.clone();
    let server = serve(move |r| match path_of(r) {
        "/option/snapshot/quote" => json(&chain_quotes()),
        "/option/snapshot/open_interest" => {
            let ts = stamp.lock().unwrap().clone();
            json(&json!({"response": [entry(6400.0, "PUT",
                json!({"open_interest": 8066, "timestamp": ts}))]}))
        }
        _ => text(472, "NO_DATA"),
    })
    .await;
    // Tuesday 2026-09-01, 05:00 New York: yesterday's report is the latest.
    let clock = Arc::new(MovableClock(Mutex::new(
        Utc.with_ymd_and_hms(2026, 9, 1, 9, 0, 0).unwrap(),
    )));
    let theta = ThetaData::with_clock(config(&server), clock.clone());
    let oi_requests = || async {
        queries_to(&server, Endpoint::OptionSnapshotOpenInterest)
            .await
            .len()
    };
    theta.chain("SPX", &sep18(), None).await.unwrap();
    // Still before the report: kept, not asked again.
    *clock.0.lock().unwrap() = Utc.with_ymd_and_hms(2026, 9, 1, 10, 0, 0).unwrap();
    theta.chain("SPX", &sep18(), None).await.unwrap();
    assert_eq!(oi_requests().await, 1);
    // 07:00 New York: the morning's report is out — ask once more.
    *reported.lock().unwrap() = "2026-09-01T06:30:13".to_string();
    *clock.0.lock().unwrap() = Utc.with_ymd_and_hms(2026, 9, 1, 11, 0, 0).unwrap();
    theta.chain("SPX", &sep18(), None).await.unwrap();
    assert_eq!(oi_requests().await, 2);
    // Today's report is kept for the rest of the day.
    *clock.0.lock().unwrap() = Utc.with_ymd_and_hms(2026, 9, 1, 19, 0, 0).unwrap();
    theta.chain("SPX", &sep18(), None).await.unwrap();
    assert_eq!(oi_requests().await, 2);
}

/// A chain whose every quote is `0 x 0` (OPRA's premarket zeros) is no
/// market: the ladder falls through rather than show a chain of blanks.
#[tokio::test]
async fn a_chain_of_nothing_but_zero_quotes_is_no_data() {
    let zero = json!({"bid": 0.0, "ask": 0.0, "timestamp": "2026-09-01T09:20:00.000"});
    let body = json!({"response": [
        entry(6400.0, "PUT", zero.clone()),
        entry(6400.0, "CALL", zero),
    ]});
    let server = serve(move |r| match path_of(r) {
        "/option/snapshot/quote" => json(&body),
        _ => text(472, "NO_DATA"),
    })
    .await;
    let err = client(&server)
        .chain("SPX", &sep18(), None)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "thetadata has no data for a market in SPXW 2026-09-18 (every quote is 0 x 0)"
    );
}
