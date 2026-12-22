//! The Theta Data client against a `wiremock` server: spot and the book's
//! quotes.
//!
//! Everything here is behaviour that only shows on the wire: the exact query
//! string of every request (`format=json` last, `YYYYMMDD`, no
//! `strike`/`right` on a whole-expiry call), one request per `(root,
//! expiry)` however many legs, the sentence every status code turns into, a
//! terminal that is not running, one that is too slow, one that answers CSV
//! or HTML, the 429/571 retries, the concurrency cap, the sticky greeks
//! downgrade — and that nothing outside the closed set of read paths is ever
//! requested (the terminal has a GET that shuts it down).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{json, Value};
use wingspan_core::contract::{OptionContract, Right, Settlement};
use wingspan_core::market::{GreeksHint, Health};
use wingspan_marketdata::thetadata::VEGA_DIVISOR;
use wingspan_marketdata::{
    Endpoint, FixedClock, GreeksMode, GreeksTier, MarketDataError, OptionQuoteSource, SpotSource,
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

fn sep18() -> NaiveDate {
    day(2026, 9, 18)
}

fn contract(root: &str, expiry: NaiveDate, strike: i64, right: Right) -> OptionContract {
    OptionContract {
        underlying: "SPX".into(),
        root: root.into(),
        expiry,
        settlement: if root == "SPX" {
            Settlement::Am
        } else {
            Settlement::Pm
        },
        strike: Decimal::from(strike),
        right,
        multiplier: 100,
    }
}

// ---------------------------------------------------------------- server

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
        .with_base_url(server.uri())
        .with_retries(3, Duration::from_millis(1), Duration::from_millis(4))
}

fn client_with(config: ThetaDataConfig) -> ThetaData {
    ThetaData::with_clock(config, Arc::new(FixedClock(now())))
}

fn client(server: &MockServer) -> ThetaData {
    client_with(config(server))
}

fn greeks_client(server: &MockServer) -> ThetaData {
    client_with(config(server).with_greeks(GreeksMode::ThetaData))
}

fn path_of(request: &Request) -> &str {
    request.url.path().strip_prefix("/v3").unwrap_or("")
}

fn json(body: &Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.to_string().into_bytes(), "application/json")
}

fn text(status: u16, body: &str) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_raw(body.as_bytes().to_vec(), "text/plain")
}

fn query_param(request: &Request, key: &str) -> Option<String> {
    request
        .url
        .query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

async fn requests(server: &MockServer) -> Vec<(String, String)> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| {
            (
                r.url.path().to_string(),
                r.url.query().unwrap_or("").to_string(),
            )
        })
        .collect()
}

async fn requests_to(server: &MockServer, endpoint: Endpoint) -> Vec<String> {
    requests(server)
        .await
        .into_iter()
        .filter(|(p, _)| p == &format!("/v3{}", endpoint.path()))
        .map(|(_, q)| q)
        .collect()
}

/// One `{contract, data}` entry with one NBBO row.
fn quote_entry(
    root: &str,
    expiry: &str,
    strike: f64,
    right: &str,
    bid: f64,
    ask: f64,
    ts: &str,
) -> Value {
    json!({
        "contract": {"symbol": root, "strike": strike, "right": right, "expiration": expiry},
        "data": [{"ask_size": 25, "ask_condition": 50, "bid_size": 5, "ask_exchange": 6,
                  "bid_exchange": 6, "ask": ask, "bid": bid, "bid_condition": 50, "timestamp": ts}]
    })
}

fn greeks_entry(root: &str, expiry: &str, strike: f64, right: &str, gamma: Option<f64>) -> Value {
    let mut data = json!({"underlying_price": 6395.78, "delta": -0.2512, "implied_vol": 0.1834,
        "theta": -1.9876, "iv_error": 0.0001, "epsilon": -9.7, "lambda": 16.1, "ask": 12.7,
        "rho": -9.1, "bid": 12.3, "underlying_timestamp": "2026-09-01T10:14:59.988",
        "vega": 512.34, "timestamp": "2026-09-01T10:14:59.805"});
    if let Some(gamma) = gamma {
        data["gamma"] = json!(gamma);
        data["vanna"] = json!(0.1);
    }
    json!({
        "contract": {"symbol": root, "strike": strike, "right": right, "expiration": expiry},
        "data": [data]
    })
}

/// The SPXW 2026-09-18 whole expiry: three strikes, both rights.
fn sep18_quotes() -> Value {
    let ts = "2026-09-01T10:14:59.805";
    json!({"response": [
        quote_entry("SPXW", "2026-09-18", 6375.0, "PUT", 11.1, 11.5, ts),
        quote_entry("SPXW", "2026-09-18", 6400.0, "PUT", 12.3, 12.7, ts),
        quote_entry("SPXW", "2026-09-18", 6400.0, "CALL", 0.0, 0.0, ts),
        quote_entry("SPXW", "2026-09-18", 6425.0, "CALL", 0.0, 0.10, ts),
        quote_entry("SPXW", "2026-09-18", 6425.0, "PUT", 25.0, 25.6, ts),
    ]})
}

fn sep18_greeks(gamma: bool) -> Value {
    let g = gamma.then_some(0.0021);
    json!({"response": [
        greeks_entry("SPXW", "2026-09-18", 6400.0, "PUT", g),
        greeks_entry("SPXW", "2026-09-18", 6425.0, "PUT", g),
    ]})
}

/// A terminal answering the SPXW Sep-18 expiry (quotes and greeks), with a
/// configurable status for the two greeks endpoints.
async fn book_server(all_status: u16, first_order_status: u16) -> MockServer {
    serve(move |r| match path_of(r) {
        "/option/snapshot/quote" => json(&sep18_quotes()),
        "/option/snapshot/greeks/all" if all_status == 200 => json(&sep18_greeks(true)),
        "/option/snapshot/greeks/all" => text(all_status, "PERMISSION"),
        "/option/snapshot/greeks/first_order" if first_order_status == 200 => {
            json(&sep18_greeks(false))
        }
        "/option/snapshot/greeks/first_order" => text(first_order_status, "PERMISSION"),
        _ => text(404, "NO_IMPL"),
    })
    .await
}

fn book() -> Vec<OptionContract> {
    vec![
        contract("SPXW", sep18(), 6400, Right::Put),
        contract("SPXW", sep18(), 6425, Right::Call),
        contract("SPXW", sep18(), 6425, Right::Put),
    ]
}

/// Every path any request took is in the closed set; none is the shutdown.
async fn assert_closed_set(server: &MockServer) {
    for (path, _) in requests(server).await {
        assert!(!path.contains("shutdown"), "{path}");
        let relative = path.strip_prefix("/v3").expect("every path is under /v3");
        assert!(
            Endpoint::from_path(relative).is_some(),
            "{path} is not in the closed set"
        );
    }
}

// ------------------------------------------------------------------ spot

#[tokio::test]
async fn spot_asks_the_index_snapshot_and_takes_the_change_from_the_prior_close() {
    let server = serve(|r| match path_of(r) {
        "/index/snapshot/price" => json(&json!({"response": [
            {"symbol": "SPX", "price": 6395.78, "timestamp": "2026-09-01T10:14:58"}
        ]})),
        "/index/history/eod" => json(&json!({"response": [
            {"ask_size":0,"last_trade":"2026-08-31T16:03:03","created":"2026-08-31T17:19:50.198",
             "ask_condition":0,"count":0,"volume":0,"high":6420.43,"low":6380.51,"bid_size":0,
             "ask_exchange":0,"bid_exchange":0,"ask":0.00,"bid":0.00,"bid_condition":0,
             "close":6410.28,"open":6400.15}
        ]})),
        _ => text(404, "NO_IMPL"),
    })
    .await;
    let theta = client(&server);
    let spot = theta.spot("SPX").await.unwrap();
    assert_eq!(spot.symbol, "SPX");
    assert_eq!(spot.last, dec!(6395.78));
    assert_eq!(spot.change, Some(dec!(-14.50)));
    // 10:14:58 New York in summer is 14:14:58 UTC.
    assert_eq!(spot.as_of.to_rfc3339(), "2026-09-01T14:14:58+00:00");

    assert_eq!(
        requests_to(&server, Endpoint::IndexSnapshotPrice).await,
        vec!["symbol=SPX&format=json"]
    );
    // The previous trading day of Tuesday 2026-09-01 is Monday 08-31.
    assert_eq!(
        requests_to(&server, Endpoint::IndexHistoryEod).await,
        vec!["symbol=SPX&start_date=20260831&end_date=20260831&format=json"]
    );

    // The close of a past day never changes: the second spot does not ask.
    theta.spot("SPX").await.unwrap();
    assert_eq!(
        requests_to(&server, Endpoint::IndexHistoryEod).await.len(),
        1
    );
    assert_eq!(
        requests_to(&server, Endpoint::IndexSnapshotPrice)
            .await
            .len(),
        2
    );
    assert_eq!(SpotSource::health(&theta), Health::Ready);
    assert_eq!(theta.status().last_success, Some(now()));
    assert_closed_set(&server).await;
}

#[tokio::test]
async fn a_weekend_snapshot_is_fridays_print_with_fridays_change() {
    // Saturday: the snapshot is Friday's last message, stamped Friday.
    let server = serve(|r| match path_of(r) {
        "/index/snapshot/price" => json(&json!({"response": [
            {"price": "6402.10", "timestamp": "2026-08-28T16:02:06.1", "symbol": "SPX"}
        ]})),
        "/index/history/eod" => {
            assert_eq!(query_param(r, "start_date").as_deref(), Some("20260827"));
            json(&json!({"response": [{"close": 6400.0, "last_trade": "2026-08-27T16:01:00"}]}))
        }
        _ => text(404, "NO_IMPL"),
    })
    .await;
    let saturday = Utc.with_ymd_and_hms(2026, 8, 29, 15, 0, 0).unwrap();
    let theta = ThetaData::with_clock(config(&server), Arc::new(FixedClock(saturday)));
    let spot = theta.spot("SPX").await.unwrap();
    assert_eq!(spot.as_of.to_rfc3339(), "2026-08-28T20:02:06.100+00:00");
    assert_eq!(spot.change, Some(dec!(2.10)));
}

#[tokio::test]
async fn a_failed_or_missing_prior_close_leaves_the_change_unknown() {
    for eod in [
        text(500, "boom"),
        text(472, "NO_DATA"),
        json(&json!({"response": []})),
        json(&json!({"response": [{"close": 0.0, "last_trade": "2026-08-31T16:00:00"}]})),
        // A report for another day is not this day's close.
        json(&json!({"response": [{"close": 6000.0, "last_trade": "2026-08-28T16:00:00"}]})),
    ] {
        let server = serve(move |r| match path_of(r) {
            "/index/snapshot/price" => json(&json!({"response": [
                {"symbol": "SPX", "price": 6395.78, "timestamp": "2026-09-01T10:14:58"}
            ]})),
            "/index/history/eod" => eod.clone(),
            _ => text(404, "NO_IMPL"),
        })
        .await;
        let theta = client(&server);
        let spot = theta.spot("SPX").await.unwrap();
        assert_eq!(spot.last, dec!(6395.78));
        assert_eq!(spot.change, None);
        assert_eq!(SpotSource::health(&theta), Health::Ready);
    }
}

#[tokio::test]
async fn no_positive_index_price_is_no_data() {
    for answer in [
        json(&json!({"response": []})),
        text(472, "NO_DATA"),
        json(
            &json!({"response": [{"symbol": "SPX", "price": 0.0, "timestamp": "2026-09-01T09:30:00"}]}),
        ),
        json(
            &json!({"response": [{"symbol": "SPX", "price": -1, "timestamp": "2026-09-01T09:30:00"}]}),
        ),
    ] {
        let server = serve(move |_| answer.clone()).await;
        let theta = client(&server);
        let err = theta.spot("SPX").await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "thetadata has no data for the SPX index price"
        );
        assert_eq!(
            SpotSource::health(&theta),
            Health::Degraded("thetadata has no data for the SPX index price".into())
        );
    }
}

// ---------------------------------------------------------------- quotes

#[tokio::test]
async fn the_book_costs_one_whole_expiry_request_per_root_and_expiry() {
    let oct16 = day(2026, 10, 16);
    let server = serve(move |r| {
        let expiry = query_param(r, "expiration").unwrap_or_default();
        let symbol = query_param(r, "symbol").unwrap_or_default();
        match (path_of(r), symbol.as_str(), expiry.as_str()) {
            ("/option/snapshot/quote", "SPXW", "20260918") => json(&sep18_quotes()),
            ("/option/snapshot/quote", "SPX", "20261016") => json(&json!({"response": [
                quote_entry("SPX", "2026-10-16", 6000.0, "PUT", 30.1, 30.9, "2026-09-01T10:14:00")
            ]})),
            ("/option/snapshot/quote", "XSP", "20260918") => json(&json!({"response": [
                quote_entry("XSP", "2026-09-18", 640.0, "PUT", 1.24, 1.26, "2026-09-01T10:14:00")
            ]})),
            _ => text(472, "NO_DATA"),
        }
    })
    .await;
    let theta = client(&server);
    let mut legs = book();
    legs.push(contract("SPX", oct16, 6000, Right::Put));
    // The same contract twice, and an XSP leg, which has quotes of its own.
    legs.push(contract("SPXW", sep18(), 6400, Right::Put));
    let mut xsp = contract("XSP", sep18(), 640, Right::Put);
    xsp.underlying = "XSP".into();
    legs.push(xsp);
    // Expired, and an AM contract on its own expiry date: never asked.
    legs.push(contract("SPXW", day(2026, 8, 31), 6400, Right::Put));
    legs.push(contract("SPX", day(2026, 9, 1), 6400, Right::Put));

    let quotes = theta.quotes(&legs).await.unwrap();
    let mut queries = requests_to(&server, Endpoint::OptionSnapshotQuote).await;
    queries.sort();
    assert_eq!(
        queries,
        vec![
            "symbol=SPX&expiration=20261016&format=json",
            "symbol=SPXW&expiration=20260918&format=json",
            "symbol=XSP&expiration=20260918&format=json",
        ],
        "one request per (root, expiry); never strike or right"
    );
    assert_eq!(requests(&server).await.len(), 3, "nothing else, no greeks");
    // Three SPXW legs (the duplicate once), the SPX one and the XSP one.
    assert_eq!(quotes.len(), 5);
    let put = quotes
        .iter()
        .find(|q| q.contract == contract("SPXW", sep18(), 6400, Right::Put))
        .unwrap();
    assert_eq!(put.bid, Some(dec!(12.3)));
    assert_eq!(put.ask, Some(dec!(12.7)));
    assert_eq!(put.mark, Some(dec!(12.5)));
    assert_eq!(put.last, None);
    assert_eq!(
        put.iv_hint, None,
        "never set: the solver must not be seeded"
    );
    assert_eq!(put.greeks_hint, None, "computed mode");
    assert_eq!(put.volume, None);
    assert_eq!(put.open_interest, None);
    assert_eq!(put.as_of.to_rfc3339(), "2026-09-01T14:14:59.805+00:00");
    // `0 x 0.10` is a real zero bid.
    let call = quotes
        .iter()
        .find(|q| q.contract == contract("SPXW", sep18(), 6425, Right::Call))
        .unwrap();
    assert_eq!(
        (call.bid, call.ask, call.mark),
        (Some(dec!(0)), Some(dec!(0.10)), Some(dec!(0.05)))
    );
    assert_eq!(OptionQuoteSource::health(&theta), Health::Ready);
    assert_closed_set(&server).await;
}

#[tokio::test]
async fn the_requested_contract_value_is_returned_whatever_the_wire_spells() {
    // The terminal prints 6400.000; the book holds 6400 at a different scale.
    let server = serve(|_| json(&sep18_quotes())).await;
    let theta = client(&server);
    let mut leg = contract("SPXW", sep18(), 6400, Right::Put);
    leg.strike = dec!(6400.00);
    let quotes = theta.quotes(std::slice::from_ref(&leg)).await.unwrap();
    assert_eq!(quotes.len(), 1);
    assert_eq!(quotes[0].contract.to_tos_code(), leg.to_tos_code());
    assert_eq!(quotes[0].contract.strike.to_string(), "6400.00");
}

#[tokio::test]
async fn a_partial_answer_is_normal_and_zero_quotes_is_no_data() {
    let server = serve(|_| json(&sep18_quotes())).await;
    let theta = client(&server);
    let mut legs = book();
    legs.push(contract("SPXW", sep18(), 9999, Right::Call));
    let quotes = theta.quotes(&legs).await.unwrap();
    assert_eq!(quotes.len(), 3, "the fourth strike is not listed");

    // `0 x 0` beside a real market is a quote with no market — still a quote.
    let zero = contract("SPXW", sep18(), 6400, Right::Call);
    let quoted = contract("SPXW", sep18(), 6400, Right::Put);
    let quotes = theta.quotes(&[zero.clone(), quoted]).await.unwrap();
    let z = quotes.iter().find(|q| q.contract == zero).unwrap();
    assert_eq!((z.bid, z.ask, z.mark), (None, None, None));
    // But an answer that is `0 x 0` everywhere (OPRA's premarket zeros) is
    // no market at all: the ladder must fall through, not publish a book
    // without marks.
    let err = theta.quotes(std::slice::from_ref(&zero)).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "thetadata has no data for a market in any of the 1 requested contracts (every quote \
         is 0 x 0)"
    );

    let err = theta
        .quotes(&[
            contract("SPXW", sep18(), 9999, Right::Call),
            contract("SPXW", sep18(), 9998, Right::Call),
        ])
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "thetadata has no data for any of the 2 requested contracts"
    );
    assert_eq!(
        OptionQuoteSource::health(&theta),
        Health::Degraded("thetadata has no data for any of the 2 requested contracts".into())
    );
    // A later success clears it.
    theta.quotes(&book()).await.unwrap();
    assert_eq!(OptionQuoteSource::health(&theta), Health::Ready);

    // Empty in, empty out, no request.
    let before = requests(&server).await.len();
    assert!(theta.quotes(&[]).await.unwrap().is_empty());
    assert_eq!(requests(&server).await.len(), before);
}

#[tokio::test]
async fn a_row_without_a_readable_timestamp_is_dropped() {
    let server = serve(|_| {
        json(&json!({"response": [
            {"contract": {"symbol":"SPXW","strike":6400.0,"right":"PUT","expiration":"2026-09-18"},
             "data": [{"bid": 1.0, "ask": 1.2}]},
            {"contract": {"symbol":"SPXW","strike":6425.0,"right":"PUT","expiration":"2026-09-18"},
             "data": [{"bid": 1.0, "ask": 1.2, "timestamp": "yesterday"},
                      {"bid": 2.0, "ask": 2.2, "timestamp": "2026-09-01T10:00:00.5"}]}
        ]}))
    })
    .await;
    let quotes = client(&server).quotes(&book()).await.unwrap();
    assert_eq!(quotes.len(), 1);
    assert_eq!(quotes[0].bid, Some(dec!(2.0)));
    assert_eq!(
        quotes[0].as_of.to_rfc3339(),
        "2026-09-01T14:00:00.500+00:00"
    );
}

#[tokio::test]
async fn one_failed_group_fails_the_whole_call() {
    let server = serve(|r| match query_param(r, "expiration").as_deref() {
        Some("20260918") => json(&sep18_quotes()),
        _ => text(500, "boom"),
    })
    .await;
    let theta = client(&server);
    let mut legs = book();
    legs.push(contract("SPX", day(2026, 10, 16), 6000, Right::Put));
    let err = theta.quotes(&legs).await.unwrap_err();
    assert_eq!(err.to_string(), "thetadata returned HTTP 500: boom");
    // But a group that simply has no data (472) is not a failure.
    let server = serve(|r| match query_param(r, "expiration").as_deref() {
        Some("20260918") => json(&sep18_quotes()),
        _ => text(472, "NO_DATA"),
    })
    .await;
    assert_eq!(client(&server).quotes(&legs).await.unwrap().len(), 3);
}

#[tokio::test]
async fn new_york_timestamps_land_on_the_right_utc_instant_both_sides_of_dst() {
    for (now, ts, want) in [
        // The Friday before fall-back: EDT.
        (
            Utc.with_ymd_and_hms(2026, 10, 30, 14, 0, 0).unwrap(),
            "2026-10-30T10:00:00",
            "2026-10-30T14:00:00+00:00",
        ),
        // The Monday after: EST.
        (
            Utc.with_ymd_and_hms(2026, 11, 2, 15, 0, 0).unwrap(),
            "2026-11-02T10:00:00",
            "2026-11-02T15:00:00+00:00",
        ),
        // Spring forward 2027-03-14: the Friday before (EST), the Monday after (EDT).
        (
            Utc.with_ymd_and_hms(2027, 3, 12, 15, 0, 0).unwrap(),
            "2027-03-12T10:00:00.25",
            "2027-03-12T15:00:00.250+00:00",
        ),
        (
            Utc.with_ymd_and_hms(2027, 3, 15, 14, 0, 0).unwrap(),
            "2027-03-15T10:00:00",
            "2027-03-15T14:00:00+00:00",
        ),
    ] {
        let expiry = day(2027, 6, 18);
        let server = serve(move |_| {
            json(&json!({"response": [
                quote_entry("SPXW", "2027-06-18", 6400.0, "PUT", 1.0, 1.2, ts)
            ]}))
        })
        .await;
        let theta = ThetaData::with_clock(config(&server), Arc::new(FixedClock(now)));
        let quotes = theta
            .quotes(&[contract("SPXW", expiry, 6400, Right::Put)])
            .await
            .unwrap();
        assert_eq!(quotes[0].as_of.to_rfc3339(), want, "{ts}");
    }
}

// --------------------------------------------------------------- errors

#[tokio::test]
async fn every_status_code_becomes_its_sentence() {
    for (status, sentence) in [
        (404, "thetadata returned HTTP 404: the Theta Terminal does not know /option/snapshot/quote — update the Theta Terminal"),
        (410, "thetadata returned HTTP 410: that is a v2 Theta Terminal; Wingspan needs v3"),
        (470, "thetadata returned HTTP 470: the Theta Terminal reported a general error: GENERAL"),
        (471, "thetadata returned HTTP 471: your Theta Data subscription does not include option quotes (Options Value or better)"),
        (473, "thetadata returned HTTP 473: the Theta Terminal refused the request's parameters: GENERAL"),
        (474, "thetadata returned HTTP 474: Theta Terminal has lost its connection to Theta Data"),
        (475, "thetadata returned HTTP 475: the Theta Terminal could not parse the request: GENERAL"),
        (476, "thetadata returned HTTP 476: the Theta Terminal saw this machine switch between 127.0.0.1 and localhost — use one spelling in [thetadata] base_url and restart the terminal"),
        (477, "thetadata returned HTTP 477: GENERAL"),
        (478, "thetadata returned HTTP 478: more than one Theta Terminal is running with your login — close the others"),
        (500, "thetadata returned HTTP 500: GENERAL"),
        (570, "thetadata returned HTTP 570: the request was too large for the Theta Terminal"),
        (572, "thetadata returned HTTP 572: the Theta Terminal hit an internal error: GENERAL"),
    ] {
        let server = serve(move |_| text(status, "GENERAL")).await;
        let theta = client(&server);
        let err = theta.quotes(&book()).await.unwrap_err();
        assert_eq!(err.to_string(), sentence, "{status}");
        assert!(matches!(err, MarketDataError::Http { status: s, .. } if s == status));
        assert_eq!(
            requests(&server).await.len(),
            1,
            "{status} is not retried"
        );
        assert_eq!(
            OptionQuoteSource::health(&theta),
            Health::Degraded(sentence.to_string())
        );
    }
    // The spot's 471 names the index subscription.
    let server = serve(|_| text(471, "PERMISSION")).await;
    let err = client(&server).spot("SPX").await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "thetadata returned HTTP 471: your Theta Data subscription does not include real-time index data (Indices Standard or Pro)"
    );
}

#[tokio::test]
async fn a_terminal_that_is_not_running_is_unreachable_at_once() {
    // A port nothing listens on: bind it, then let it go.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let theta =
        client_with(ThetaDataConfig::default().with_base_url(format!("http://127.0.0.1:{port}")));
    let started = Instant::now();
    let err = theta.spot("SPX").await.unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "refused, not timed out"
    );
    let sentence = format!(
        "thetadata is unreachable: Theta Terminal is not running at http://127.0.0.1:{port}/v3"
    );
    assert_eq!(err.to_string(), sentence);
    assert_eq!(
        SpotSource::health(&theta),
        Health::Unavailable(sentence.clone())
    );
    assert!(theta.status().unreachable);
    let err = theta.quotes(&book()).await.unwrap_err();
    assert_eq!(err.to_string(), sentence);
    assert_eq!(
        OptionQuoteSource::health(&theta),
        Health::Unavailable(sentence)
    );
}

#[tokio::test]
async fn a_slow_terminal_times_out_with_the_snapshot_timeout() {
    let server = serve(|_| json(&sep18_quotes()).set_delay(Duration::from_millis(800))).await;
    let theta = client_with(
        config(&server).with_timeouts(Duration::from_millis(150), Duration::from_secs(5)),
    );
    let err = theta.quotes(&book()).await.unwrap_err();
    assert!(matches!(err, MarketDataError::Timeout { .. }), "{err}");
    assert_eq!(err.to_string(), "thetadata did not answer within 0.15s");
    assert!(!theta.status().unreachable, "slow is not down");
    assert_eq!(requests(&server).await.len(), 1, "a timeout is not retried");
}

#[tokio::test]
async fn a_csv_or_html_body_where_json_was_expected_is_a_decode_error() {
    let csv = "timestamp,symbol,expiration,strike,right,bid_size,bid_exchange,bid,bid_condition,ask_size,ask_exchange,ask,ask_condition\r\n2025-08-20T15:59:59.805,AAPL,2026-01-16,275.000,CALL,5,6,1.47,50,25,6,1.50,50\r\n";
    for (content_type, body, want) in [
        (
            "text/csv",
            csv,
            "thetadata sent something we could not read: expected JSON from /option/snapshot/quote, got text/csv: timestamp,symbol,expiration,strike,right,bid_size,bid_exchange,bid,bid_condition",
        ),
        (
            "text/html",
            "<!DOCTYPE html><html><body>quotes</body></html>",
            "thetadata sent something we could not read: expected JSON from /option/snapshot/quote, got text/html: <!DOCTYPE html><html><body>quotes</body></html>",
        ),
        (
            "application/json",
            "{\"header\": {\"format\": \"json\"}}",
            "thetadata sent something we could not read: expected JSON from /option/snapshot/quote, got application/json: {\"header\": {\"format\": \"json\"}}",
        ),
    ] {
        let server = serve(move |_| {
            ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), content_type)
        })
        .await;
        let err = client(&server).quotes(&book()).await.unwrap_err();
        assert!(matches!(err, MarketDataError::Decode { .. }), "{err}");
        assert_eq!(err.to_string(), want);
    }
    // Rows that are all unreadable are a decode error, not "no data".
    let server = serve(|_| json(&json!({"response": [1, "two", {"contract": {}}]}))).await;
    let err = client(&server).quotes(&book()).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "thetadata sent something we could not read: none of the 3 rows from /option/snapshot/quote could be read"
    );
}

// --------------------------------------------------------------- retries

/// Answers `status` the first `times` requests, then `then`.
fn flaky(
    status: u16,
    times: usize,
    then: ResponseTemplate,
) -> (Arc<AtomicUsize>, impl Fn(&Request) -> ResponseTemplate) {
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    (count, move |_: &Request| {
        if seen.fetch_add(1, Ordering::SeqCst) < times {
            text(status, "SLOW DOWN")
        } else {
            then.clone()
        }
    })
}

#[tokio::test]
async fn a_429_or_a_571_is_retried_with_the_deterministic_backoff() {
    for status in [429, 571] {
        let (count, handler) = flaky(status, 2, json(&sep18_quotes()));
        let server = serve(handler).await;
        let theta = client_with(config(&server).with_retries(
            3,
            Duration::from_millis(60),
            Duration::from_millis(500),
        ));
        let started = Instant::now();
        let quotes = theta.quotes(&book()).await.unwrap();
        let elapsed = started.elapsed();
        assert_eq!(quotes.len(), 3);
        assert_eq!(count.load(Ordering::SeqCst), 3, "{status}: two retries");
        // 60 ms then 120 ms, no jitter.
        assert!(
            elapsed >= Duration::from_millis(180),
            "{status}: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(1500),
            "{status}: {elapsed:?}"
        );
        assert_eq!(OptionQuoteSource::health(&theta), Health::Ready);
    }
}

#[tokio::test]
async fn retries_are_capped_and_then_named() {
    let (count, handler) = flaky(429, usize::MAX, json(&sep18_quotes()));
    let server = serve(handler).await;
    let err = client(&server).quotes(&book()).await.unwrap_err();
    assert_eq!(count.load(Ordering::SeqCst), 4, "one try and three retries");
    assert_eq!(
        err.to_string(),
        "thetadata rate-limited us; gave up after 4 attempt(s)"
    );

    let (count, handler) = flaky(571, usize::MAX, json(&sep18_quotes()));
    let server = serve(handler).await;
    let err = client(&server).quotes(&book()).await.unwrap_err();
    assert_eq!(count.load(Ordering::SeqCst), 4);
    assert_eq!(
        err.to_string(),
        "thetadata returned HTTP 571: the Theta Terminal is still starting up — try again in a minute"
    );
}

#[tokio::test]
async fn a_retry_after_header_is_honoured() {
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    let server = serve(move |_| {
        if seen.fetch_add(1, Ordering::SeqCst) == 0 {
            text(429, "SLOW DOWN").insert_header("Retry-After", "0")
        } else {
            json(&sep18_quotes())
        }
    })
    .await;
    // A backoff far longer than the test: only Retry-After: 0 keeps it fast.
    let theta = client_with(config(&server).with_retries(
        3,
        Duration::from_secs(30),
        Duration::from_secs(30),
    ));
    let started = Instant::now();
    theta.quotes(&book()).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

// ----------------------------------------------------------- concurrency

#[tokio::test]
async fn never_more_than_max_in_flight_requests_at_the_terminal() {
    let arrivals: Arc<Mutex<Vec<Instant>>> = Arc::default();
    let log = arrivals.clone();
    let latency = Duration::from_millis(250);
    let server = serve(move |r| {
        log.lock().unwrap().push(Instant::now());
        let expiry = query_param(r, "expiration").unwrap_or_default();
        let date = NaiveDate::parse_from_str(&expiry, "%Y%m%d").unwrap();
        let iso = date.format("%Y-%m-%d").to_string();
        json(&json!({"response": [
            quote_entry("SPXW", &iso, 6400.0, "PUT", 1.0, 1.2, "2026-09-01T10:00:00")
        ]}))
        .set_delay(latency)
    })
    .await;
    let theta = client_with(config(&server).with_max_in_flight(2));
    // Six expiries: six requests, at most two at a time.
    let legs: Vec<OptionContract> = (0..6)
        .map(|i| {
            contract(
                "SPXW",
                day(2026, 9, 18) + chrono::Duration::days(7 * i),
                6400,
                Right::Put,
            )
        })
        .collect();
    let started = Instant::now();
    let quotes = theta.quotes(&legs).await.unwrap();
    assert_eq!(quotes.len(), 6);
    let elapsed = started.elapsed();
    assert!(elapsed >= latency * 3, "three waves of two: {elapsed:?}");
    let arrivals = arrivals.lock().unwrap().clone();
    assert_eq!(arrivals.len(), 6);
    let max_overlap = arrivals
        .iter()
        .map(|at| {
            arrivals
                .iter()
                .filter(|other| **other <= *at && *at < **other + latency)
                .count()
        })
        .max()
        .unwrap();
    assert_eq!(max_overlap, 2, "parallel, but capped at two");
    assert_eq!(theta.status().max_in_flight, 2);
}

// ---------------------------------------------------------------- greeks

#[tokio::test]
async fn computed_mode_makes_zero_greeks_requests() {
    let server = book_server(200, 200).await;
    let theta = client(&server);
    for _ in 0..3 {
        let quotes = theta.quotes(&book()).await.unwrap();
        assert!(quotes.iter().all(|q| q.greeks_hint.is_none()));
    }
    for (path, _) in requests(&server).await {
        assert!(!path.contains("greeks"), "{path}");
    }
    assert_eq!(theta.status().greeks_tier, None);
}

#[tokio::test]
async fn options_standard_downgrades_to_first_order_once_and_for_good() {
    let server = book_server(471, 200).await;
    let theta = greeks_client(&server);
    // Three expiries' worth of groups at once: they share one wasted 471.
    let mut legs = book();
    legs.push(contract("SPXW", day(2026, 9, 25), 6400, Right::Put));
    legs.push(contract("SPXW", day(2026, 10, 2), 6400, Right::Put));
    let quotes = theta.quotes(&legs).await.unwrap();
    assert_eq!(quotes.len(), 3, "only Sep-18 is quoted");
    assert_eq!(
        requests_to(&server, Endpoint::OptionSnapshotGreeksAll).await,
        vec!["symbol=SPXW&expiration=20260918&format=json"],
        "one /all 471 between the groups"
    );
    let put = quotes
        .iter()
        .find(|q| q.contract == contract("SPXW", sep18(), 6400, Right::Put))
        .unwrap();
    assert_eq!(
        put.greeks_hint,
        Some(GreeksHint {
            delta: Some(-0.2512),
            gamma: None,
            theta: Some(-1.9876),
            vega: Some(512.34 / VEGA_DIVISOR),
        })
    );
    assert_eq!(put.iv_hint, None);
    // The contract with no greeks row has no hint, and still a quote.
    let call = quotes
        .iter()
        .find(|q| q.contract == contract("SPXW", sep18(), 6425, Right::Call))
        .unwrap();
    assert_eq!(call.greeks_hint, None);
    let status = theta.status();
    assert_eq!(status.greeks_tier, Some(GreeksTier::FirstOrder));
    assert_eq!(status.greeks_error, None, "a 471 on /all is not an error");
    assert_eq!(OptionQuoteSource::health(&theta), Health::Ready);

    // From now on /all is never asked again.
    theta.quotes(&book()).await.unwrap();
    assert_eq!(
        requests_to(&server, Endpoint::OptionSnapshotGreeksAll)
            .await
            .len(),
        1
    );
    let first_order = requests_to(&server, Endpoint::OptionSnapshotGreeksFirstOrder).await;
    assert_eq!(first_order.len(), 4);
    assert!(first_order.contains(&"symbol=SPXW&expiration=20260918&format=json".to_string()));
    assert_closed_set(&server).await;
}

/// What a real v3 terminal on Options Standard answers `/greeks/all` with
/// (2026-12-14): **403**, not the documented 471, a sentence of its own, and
/// a content type that says JSON. On 0.8.0 this was "a greeks failure", so
/// `greeks = "thetadata"` never got any greeks at all.
const REAL_REFUSAL: &str = "Requesting an option endpoint requiring a professional subscription, \
                            but you only have a STANDARD subscription. Please consider \
                            upgrading! ( https://www.thetadata.net/subscribe )";

fn real_refusal() -> ResponseTemplate {
    ResponseTemplate::new(403).set_body_raw(REAL_REFUSAL.as_bytes().to_vec(), "application/json")
}

#[tokio::test]
async fn a_real_terminals_403_is_the_options_standard_downgrade() {
    let server = serve(|r| match path_of(r) {
        "/option/snapshot/quote" => json(&sep18_quotes()),
        "/option/snapshot/greeks/all" => real_refusal(),
        "/option/snapshot/greeks/first_order" => json(&sep18_greeks(false)),
        _ => text(404, "NO_IMPL"),
    })
    .await;
    let theta = greeks_client(&server);
    let quotes = theta.quotes(&book()).await.unwrap();
    let put = quotes
        .iter()
        .find(|q| q.contract == contract("SPXW", sep18(), 6425, Right::Put))
        .unwrap();
    let hint = put
        .greeks_hint
        .expect("first-order greeks after the refusal");
    assert!(hint.delta.is_some() && hint.theta.is_some() && hint.vega.is_some());
    assert_eq!(hint.gamma, None, "gamma is Options Pro's");
    let status = theta.status();
    assert_eq!(status.greeks_tier, Some(GreeksTier::FirstOrder));
    assert_eq!(
        status.greeks_error, None,
        "a refusal of /all is not an error"
    );
    assert_eq!(OptionQuoteSource::health(&theta), Health::Ready);

    // Learnt once: /all is never asked again.
    theta.quotes(&book()).await.unwrap();
    assert_eq!(
        requests_to(&server, Endpoint::OptionSnapshotGreeksAll)
            .await
            .len(),
        1
    );
    assert_eq!(
        requests_to(&server, Endpoint::OptionSnapshotGreeksFirstOrder)
            .await
            .len(),
        2
    );
}

#[tokio::test]
async fn a_403_on_both_greeks_endpoints_is_no_greeks_subscription() {
    let server = serve(|r| match path_of(r) {
        "/option/snapshot/quote" => json(&sep18_quotes()),
        "/option/snapshot/greeks/all" | "/option/snapshot/greeks/first_order" => real_refusal(),
        _ => text(404, "NO_IMPL"),
    })
    .await;
    let theta = greeks_client(&server);
    let quotes = theta.quotes(&book()).await.unwrap();
    assert_eq!(quotes.len(), 3, "the quotes are still served");
    assert!(quotes.iter().all(|q| q.greeks_hint.is_none()));
    let status = theta.status();
    assert_eq!(status.greeks_tier, Some(GreeksTier::Unavailable));
    assert_eq!(
        status.greeks_error.as_deref(),
        Some(
            "thetadata returned HTTP 403: your Theta Data subscription does not include option \
             greeks (Options Standard or Pro)"
        )
    );
    theta.quotes(&book()).await.unwrap();
    let greeks_requests = requests(&server)
        .await
        .into_iter()
        .filter(|(p, _)| p.contains("greeks"))
        .count();
    assert_eq!(greeks_requests, 2, "never asked again");
}

#[tokio::test]
async fn options_pro_gets_gamma_from_greeks_all() {
    let server = book_server(200, 200).await;
    let theta = greeks_client(&server);
    let quotes = theta.quotes(&book()).await.unwrap();
    let put = quotes
        .iter()
        .find(|q| q.contract == contract("SPXW", sep18(), 6425, Right::Put))
        .unwrap();
    let hint = put.greeks_hint.unwrap();
    assert_eq!(hint.gamma, Some(0.0021));
    assert_eq!(hint.vega, Some(5.1234));
    assert_eq!(theta.status().greeks_tier, Some(GreeksTier::All));
    assert!(
        requests_to(&server, Endpoint::OptionSnapshotGreeksFirstOrder)
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn no_greeks_subscription_serves_quotes_without_hints_and_stops_asking() {
    let server = book_server(471, 471).await;
    let theta = greeks_client(&server);
    let quotes = theta.quotes(&book()).await.unwrap();
    assert_eq!(quotes.len(), 3, "the quotes are still served");
    assert!(quotes.iter().all(|q| q.greeks_hint.is_none()));
    let status = theta.status();
    assert_eq!(status.greeks_tier, Some(GreeksTier::Unavailable));
    let reason = "thetadata returned HTTP 471: your Theta Data subscription does not include option greeks (Options Standard or Pro)";
    assert_eq!(status.greeks_error.as_deref(), Some(reason));
    assert_eq!(
        OptionQuoteSource::health(&theta),
        Health::Degraded(format!("greeks are computed by Wingspan: {reason}"))
    );
    let greeks_requests = || async {
        requests(&server)
            .await
            .into_iter()
            .filter(|(p, _)| p.contains("greeks"))
            .count()
    };
    assert_eq!(greeks_requests().await, 2);
    theta.quotes(&book()).await.unwrap();
    theta.quotes(&book()).await.unwrap();
    assert_eq!(greeks_requests().await, 2, "never asked again");
}

#[tokio::test]
async fn a_greeks_failure_never_fails_the_quotes_and_is_retried_next_time() {
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let fail = failing.clone();
    let server = serve(move |r| match path_of(r) {
        "/option/snapshot/quote" => json(&sep18_quotes()),
        "/option/snapshot/greeks/all" => text(471, "PERMISSION"),
        "/option/snapshot/greeks/first_order" if fail.load(Ordering::SeqCst) => text(500, "boom"),
        "/option/snapshot/greeks/first_order" => json(&sep18_greeks(false)),
        _ => text(404, "NO_IMPL"),
    })
    .await;
    let theta = greeks_client(&server);
    let quotes = theta.quotes(&book()).await.unwrap();
    assert_eq!(quotes.len(), 3);
    assert!(quotes.iter().all(|q| q.greeks_hint.is_none()));
    assert_eq!(
        OptionQuoteSource::health(&theta),
        Health::Degraded(
            "greeks are computed by Wingspan: thetadata returned HTTP 500: boom".into()
        )
    );
    failing.store(false, Ordering::SeqCst);
    let quotes = theta.quotes(&book()).await.unwrap();
    assert!(quotes.iter().any(|q| q.greeks_hint.is_some()));
    assert_eq!(theta.status().greeks_error, None);
    assert_eq!(OptionQuoteSource::health(&theta), Health::Ready);
}

#[tokio::test]
async fn unusable_greeks_rows_give_no_hint() {
    let server = serve(|r| match path_of(r) {
        "/option/snapshot/quote" => json(&sep18_quotes()),
        "/option/snapshot/greeks/all" => text(471, "PERMISSION"),
        // A failed solve (iv_error 100) and a zero IV.
        "/option/snapshot/greeks/first_order" => json(&json!({"response": [
            {"contract": {"symbol":"SPXW","strike":6400.0,"right":"PUT","expiration":"2026-09-18"},
             "data": [{"delta": 0.0, "theta": 0.0, "vega": 0.0, "implied_vol": 0.25, "iv_error": 100.0,
                       "timestamp": "2026-09-01T10:14:59"}]},
            {"contract": {"symbol":"SPXW","strike":6425.0,"right":"PUT","expiration":"2026-09-18"},
             "data": [{"delta": -0.5, "theta": -1.0, "vega": 300.0, "implied_vol": 0.0, "iv_error": 0.0,
                       "timestamp": "2026-09-01T10:14:59"}]}
        ]})),
        _ => text(404, "NO_IMPL"),
    })
    .await;
    let quotes = greeks_client(&server).quotes(&book()).await.unwrap();
    assert!(quotes.iter().all(|q| q.greeks_hint.is_none()));
}

// ------------------------------------------------------------ closed set

#[tokio::test]
async fn the_client_never_leaves_the_closed_set_of_read_paths() {
    let server = serve(|r| match path_of(r) {
        "/index/snapshot/price" => json(&json!({"response": [
            {"symbol": "SPX", "price": 6395.78, "timestamp": "2026-09-01T10:14:58"}
        ]})),
        "/option/snapshot/quote" => json(&sep18_quotes()),
        "/option/snapshot/greeks/all" => text(471, "PERMISSION"),
        "/option/snapshot/greeks/first_order" => json(&sep18_greeks(false)),
        "/option/list/expirations" => json(&json!({"response": [
            {"symbol": query_param(r, "symbol").unwrap_or_default(), "expiration": "2026-09-18"}
        ]})),
        "/terminal/mdds/status" => text(200, "CONNECTED"),
        _ => text(472, "NO_DATA"),
    })
    .await;
    let theta = greeks_client(&server);
    theta.spot("SPX").await.unwrap();
    theta.quotes(&book()).await.unwrap();
    let listed = theta.expirations("SPX").await.unwrap();
    let _ = theta.chain("SPX", &listed[0], None).await;
    let _ = theta.probe(true).await;
    assert!(requests(&server).await.len() >= 8);
    assert_closed_set(&server).await;
    // The base URL itself cannot carry a path that would reach elsewhere.
    assert!(ThetaDataConfig::new(&format!("{}/v3/terminal/shutdown", server.uri())).is_err());
}

#[tokio::test]
async fn a_redirect_is_never_followed() {
    // Whoever answers at the base URL chooses the `Location`; following it
    // would take a GET outside the closed set — to the path that stops the
    // terminal, here.
    let server = serve(|r| match path_of(r) {
        "/terminal/shutdown" => text(200, "OK"),
        _ => ResponseTemplate::new(302).insert_header("location", "/v3/terminal/shutdown"),
    })
    .await;
    let theta = greeks_client(&server);
    let err = theta.spot("SPX").await.unwrap_err();
    match &err {
        MarketDataError::Http { status, detail, .. } => {
            assert_eq!(*status, 302);
            assert!(
                detail.ends_with(
                    "answered with a redirect, which Wingspan does not follow — [thetadata] \
                     base_url must be the Theta Terminal's own address"
                ),
                "{detail}"
            );
        }
        other => panic!("expected an HTTP error, got {other:?}"),
    }
    assert!(theta.quotes(&book()).await.is_err());
    let listed = theta.expirations("SPX").await;
    assert!(listed.is_err(), "{listed:?}");
    let _ = theta.probe(true).await;
    let seen = requests(&server).await;
    assert!(!seen.is_empty());
    assert_closed_set(&server).await;
}

#[tokio::test]
async fn health_does_no_io() {
    let server = serve(|_| text(500, "boom")).await;
    let theta = client(&server);
    assert_eq!(SpotSource::health(&theta), Health::Ready);
    assert_eq!(OptionQuoteSource::health(&theta), Health::Ready);
    let _ = theta.status();
    assert!(requests(&server).await.is_empty());
}

/// While the greeks tier is unknown the expiry groups take turns at
/// `/greeks/all`. When that turn times out, the groups waiting behind it
/// must not each wait out the same timeout in turn — the book's quotes wait
/// on the greeks, so that would hold the whole refresh for one timeout per
/// expiry.
#[tokio::test]
async fn a_failing_greeks_all_is_not_repeated_by_every_expiry_in_turn() {
    let server = serve(|r| match path_of(r) {
        "/option/snapshot/quote" => {
            let raw = query_param(r, "expiration").unwrap_or_default();
            let expiry = NaiveDate::parse_from_str(&raw, "%Y%m%d").unwrap();
            json(&json!({"response": [quote_entry(
                "SPXW",
                &expiry.to_string(),
                6400.0,
                "PUT",
                12.3,
                12.7,
                "2026-09-01T10:14:59.805",
            )]}))
        }
        "/option/snapshot/greeks/all" => {
            json(&sep18_greeks(true)).set_delay(Duration::from_millis(1500))
        }
        _ => text(404, "NO_IMPL"),
    })
    .await;
    let timeout = Duration::from_millis(300);
    let theta = client_with(
        config(&server)
            .with_greeks(GreeksMode::ThetaData)
            .with_timeouts(timeout, Duration::from_secs(5)),
    );
    let book: Vec<OptionContract> = [
        sep18(),
        day(2026, 9, 25),
        day(2026, 10, 2),
        day(2026, 10, 9),
    ]
    .into_iter()
    .map(|e| contract("SPXW", e, 6400, Right::Put))
    .collect();

    let started = Instant::now();
    let quotes = theta.quotes(&book).await.unwrap();
    let took = started.elapsed();
    assert_eq!(quotes.len(), 4, "the greeks never fail the quotes");
    assert!(quotes.iter().all(|q| q.greeks_hint.is_none()));
    assert_eq!(
        requests_to(&server, Endpoint::OptionSnapshotGreeksAll)
            .await
            .len(),
        1,
        "one timed-out /all, not one per expiry"
    );
    assert!(
        took < timeout * 3,
        "the refresh waited {took:?}: one timeout, not four in a row"
    );
    assert_eq!(
        theta.status().greeks_tier,
        None,
        "a timeout teaches nothing"
    );
    assert!(theta
        .status()
        .greeks_error
        .as_deref()
        .is_some_and(|e| e.contains("did not answer")));

    // The next refresh asks again — once.
    theta.quotes(&book).await.unwrap();
    assert_eq!(
        requests_to(&server, Endpoint::OptionSnapshotGreeksAll)
            .await
            .len(),
        2
    );
}
