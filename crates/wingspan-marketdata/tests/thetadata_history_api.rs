//! Time travel through the Theta Terminal: the real `ThetaData` client as a
//! `HistorySource`, against the fake terminal (which answers from the same
//! `FixtureSource` the expectations are computed from) and, where the exact
//! wire matters, against hand-written `wiremock` answers.
//!
//! What is pinned: the exact query of every history request (`YYYYMMDD`,
//! `HH:MM:SS.SSS`; `strike` and `right` for a book's leg, neither for a
//! chain), which groups are asked contract by contract and which whole, New
//! York time in winter and summer, an
//! instant off the minute, the 09:30 rule, `as_of = at` on every answer, the
//! listing's filtering and caching, the cache (hit on repeat, never an error,
//! bounded), the `NoHistory` sentences, the close, history greeks, and the
//! `HistoryAt` adapter end to end.

use std::sync::Arc;
use std::time::Duration;

use approx::assert_relative_eq;
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::json;
use wingspan_core::calendar::close_instant;
use wingspan_core::contract::{OptionContract, Right, Settlement};
use wingspan_core::market::{Health, OptionQuote};
use wingspan_marketdata::source::mark_of;
use wingspan_marketdata::testing::thetadata::{
    fake_now, Failure, FakeThetaTerminal, IndicesTier, OptionsTier,
};
use wingspan_marketdata::thetadata::{GREEKS_SINGLY_MAX, QUOTES_SINGLY_MAX};
use wingspan_marketdata::{
    provider, ChainExpiry, Endpoint, ExpiryKind, FixedClock, GreeksMode, HistorySource,
    MarketDataError, ProviderRegistry, SnapshotRequest, ThetaData, ThetaDataConfig,
};
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

fn day(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

/// A UTC instant.
fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, mo, d, h, mi, s).unwrap()
}

/// Thursday 2026-01-15 10:00 New York (EST, UTC-5).
fn winter() -> DateTime<Utc> {
    utc(2026, 1, 15, 15, 0, 0)
}

/// Wednesday 2026-07-15 10:00 New York (EDT, UTC-4).
fn summer() -> DateTime<Utc> {
    utc(2026, 7, 15, 14, 0, 0)
}

fn spxw(expiry: NaiveDate, strike: Decimal, right: Right) -> OptionContract {
    OptionContract {
        underlying: "SPX".into(),
        root: "SPXW".into(),
        expiry,
        settlement: Settlement::Pm,
        strike,
        right,
        multiplier: 100,
    }
}

fn feb20() -> NaiveDate {
    day(2026, 2, 20)
}

fn config(fake: &FakeThetaTerminal) -> ThetaDataConfig {
    ThetaDataConfig::new(&fake.base_url())
        .unwrap()
        .with_retries(1, Duration::from_millis(1), Duration::from_millis(2))
}

fn client(fake: &FakeThetaTerminal, mode: GreeksMode) -> ThetaData {
    ThetaData::with_clock(
        config(fake).with_greeks(mode),
        Arc::new(FixedClock(fake_now())),
    )
}

fn raw_queries(fake: &FakeThetaTerminal, endpoint: Endpoint) -> Vec<String> {
    fake.requests_to(endpoint)
        .into_iter()
        .map(|r| r.raw_query)
        .collect()
}

fn count(fake: &FakeThetaTerminal, endpoint: Endpoint) -> usize {
    fake.requests_to(endpoint).len()
}

/// The fixture's index level at `at`, as the wire prints it (cents).
fn level(fake: &FakeThetaTerminal, at: DateTime<Utc>) -> Decimal {
    format!("{:.2}", fake.fixture().history_spot(at))
        .parse()
        .unwrap()
}

/// What `quotes_at` must return for the fixture quote `q` taken at `at`.
fn expected(q: &OptionQuote, at: DateTime<Utc>) -> OptionQuote {
    let (bid, ask) = match (q.bid, q.ask) {
        (Some(b), Some(a)) if b.is_zero() && a.is_zero() => (None, None),
        other => other,
    };
    OptionQuote {
        contract: q.contract.clone(),
        bid,
        ask,
        last: None,
        mark: mark_of(bid, ask, None),
        iv_hint: None,
        greeks_hint: None,
        as_of: at,
        volume: None,
        open_interest: None,
    }
}

/// The fixture's quote of `c` at the minute `minute` (the instant the fake
/// prices it at).
fn fixture_quote(
    fake: &FakeThetaTerminal,
    c: &OptionContract,
    minute: DateTime<Utc>,
) -> OptionQuote {
    fake.fixture()
        .quote_at_spot(c, fake.fixture().history_spot(minute), minute)
}

// ------------------------------------------------------------- queries

#[tokio::test]
async fn a_books_leg_is_one_contract_request_with_new_york_time_in_winter() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake, GreeksMode::Computed);
    let c = spxw(feb20(), dec!(7750), Right::Put);
    let quotes = td
        .quotes_at(std::slice::from_ref(&c), winter())
        .await
        .unwrap();

    // 15:00 UTC is 10:00 in New York in January; the one contract wanted.
    assert_eq!(
        raw_queries(&fake, Endpoint::OptionAtTimeQuote),
        vec!["symbol=SPXW&expiration=20260220&strike=7750.000&right=put\
             &start_date=20260115&end_date=20260115\
             &time_of_day=10:00:00.000&format=json"
            .to_string()]
    );
    assert_eq!(quotes.len(), 1);
    assert_eq!(
        quotes[0],
        expected(&fixture_quote(&fake, &c, winter()), winter())
    );
}

#[tokio::test]
async fn the_same_clock_time_is_an_hour_earlier_in_utc_in_summer() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake, GreeksMode::Computed);
    let c = spxw(day(2026, 8, 21), dec!(7750), Right::Call);
    let quotes = td
        .quotes_at(std::slice::from_ref(&c), summer())
        .await
        .unwrap();
    assert_eq!(
        raw_queries(&fake, Endpoint::OptionAtTimeQuote),
        vec!["symbol=SPXW&expiration=20260821&strike=7750.000&right=call\
             &start_date=20260715&end_date=20260715\
             &time_of_day=10:00:00.000&format=json"
            .to_string()]
    );
    assert_eq!(quotes[0].as_of, summer());
}

#[tokio::test]
async fn an_instant_off_the_minute_is_floored_but_stamped_exactly() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake, GreeksMode::Computed);
    let c = spxw(feb20(), dec!(7800), Right::Call);
    let at = utc(2026, 1, 15, 15, 7, 41) + chrono::Duration::milliseconds(250);
    let quotes = td.quotes_at(std::slice::from_ref(&c), at).await.unwrap();
    assert_eq!(
        raw_queries(&fake, Endpoint::OptionAtTimeQuote),
        vec!["symbol=SPXW&expiration=20260220&strike=7800.000&right=call\
             &start_date=20260115&end_date=20260115\
             &time_of_day=10:07:00.000&format=json"
            .to_string()]
    );
    // Priced at the minute, stamped at the instant asked for.
    let minute = utc(2026, 1, 15, 15, 7, 0);
    assert_eq!(quotes[0], expected(&fixture_quote(&fake, &c, minute), at));
    assert_eq!(quotes[0].as_of, at);
}

#[tokio::test]
async fn the_spot_query_and_the_day_change_come_from_the_index_endpoints() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake, GreeksMode::Computed);
    let spot = td.spot_at("SPX", winter()).await.unwrap();

    assert_eq!(
        raw_queries(&fake, Endpoint::IndexAtTimePrice),
        vec![
            "symbol=SPX&start_date=20260115&end_date=20260115&time_of_day=10:00:00.000\
             &format=json"
                .to_string()
        ]
    );
    // The change is against the previous trading day's close.
    assert_eq!(
        raw_queries(&fake, Endpoint::IndexHistoryEod),
        vec!["symbol=SPX&start_date=20260114&end_date=20260114&format=json".to_string()]
    );
    let prev_close = level(&fake, close_instant(day(2026, 1, 14)).with_timezone(&Utc));
    assert_eq!(spot.symbol, "SPX");
    assert_eq!(spot.last, level(&fake, winter()));
    assert_eq!(spot.change, Some(spot.last - prev_close));
    assert_eq!(spot.as_of, winter());
}

// ---------------------------------------------------------- the 09:30 rule

// At the bell itself a real terminal has no index print (472) and an option's
// "at or before" quote is the overnight session's last, stamped 09:25. So
// 09:30 is read at 09:31, spot and options alike: one moment, one request.

#[tokio::test]
async fn a_spot_at_the_open_is_read_a_minute_in() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake, GreeksMode::Computed);
    // 09:30:00 New York in January.
    let at = utc(2026, 1, 15, 14, 30, 0);
    let spot = td.spot_at("SPX", at).await.unwrap();

    let queries = raw_queries(&fake, Endpoint::IndexAtTimePrice);
    assert_eq!(queries.len(), 1, "{queries:?}");
    assert!(queries[0].contains("time_of_day=09:31:00.000"));
    // The answer is the 09:31 level, stamped with the instant asked for.
    assert_eq!(spot.last, level(&fake, utc(2026, 1, 15, 14, 31, 0)));
    assert_eq!(spot.as_of, at);
}

#[tokio::test]
async fn option_quotes_at_the_open_are_read_a_minute_in_with_their_greeks() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake, GreeksMode::ThetaData);
    let at = utc(2026, 1, 15, 14, 30, 0);
    let c = spxw(feb20(), dec!(7750), Right::Put);
    let quotes = td.quotes_at(std::slice::from_ref(&c), at).await.unwrap();

    let queries = raw_queries(&fake, Endpoint::OptionAtTimeQuote);
    assert_eq!(queries.len(), 1, "{queries:?}");
    assert!(queries[0].contains("time_of_day=09:31:00.000"));
    // The greeks ride at the same minute as the quotes.
    for endpoint in [
        Endpoint::OptionHistoryGreeksAll,
        Endpoint::OptionHistoryGreeksFirstOrder,
    ] {
        for query in raw_queries(&fake, endpoint) {
            assert!(query.contains("start_time=09:31:00.000"), "{query}");
        }
    }
    let later = utc(2026, 1, 15, 14, 31, 0);
    let want = expected(&fixture_quote(&fake, &c, later), at);
    assert_eq!((quotes[0].bid, quotes[0].ask), (want.bid, want.ask));
    assert_eq!(quotes[0].as_of, at);
    assert!(quotes[0].bid.is_some() || quotes[0].ask.is_some());
    assert!(quotes[0].greeks_hint.is_some());
}

#[tokio::test]
async fn the_fake_answers_the_bell_itself_like_a_real_terminal() {
    // What `thetadata-check` saw on 2026-12-14: no index print at 09:30:00,
    // and option quotes that are the 09:25 ones.
    let fake = FakeThetaTerminal::start().await;
    let get = |path: &str, query: &str| {
        let url = format!("{}{path}?{query}", fake.base_url());
        async move { reqwest::get(url).await.unwrap() }
    };
    let index = get(
        "/index/at_time/price",
        "symbol=SPX&start_date=20260115&end_date=20260115&time_of_day=09:30:00.000&format=json",
    )
    .await;
    assert_eq!(index.status().as_u16(), 472);
    let quotes = get(
        "/option/at_time/quote",
        "symbol=SPXW&expiration=20260220&start_date=20260115&end_date=20260115\
         &time_of_day=09:30:00.000&strike=7750.000&right=put&format=json",
    )
    .await;
    assert_eq!(quotes.status().as_u16(), 200);
    let body: serde_json::Value = quotes.json().await.unwrap();
    let row = &body["response"][0]["data"][0];
    assert_eq!(row["timestamp"], "2026-01-15T09:25:00.000");
    assert!(row["ask"].as_f64().unwrap() > 0.0);
}

#[tokio::test]
async fn only_the_open_minute_is_retried() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake, GreeksMode::Computed);
    td.spot_at("SPX", utc(2026, 1, 15, 14, 45, 0))
        .await
        .unwrap();
    assert_eq!(count(&fake, Endpoint::IndexAtTimePrice), 1);
}

// ---------------------------------------------------------- stamping, mix

#[tokio::test]
async fn every_quote_of_a_mixed_book_is_stamped_at_and_unreachable_ones_are_skipped() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake, GreeksMode::Computed);
    let mut xsp = spxw(feb20(), dec!(775), Right::Put);
    xsp.underlying = "XSP".into();
    xsp.root = "XSP".into();
    let book = vec![
        spxw(feb20(), dec!(7750), Right::Put),
        spxw(feb20(), dec!(7800), Right::Call),
        spxw(day(2026, 3, 20), dec!(7500), Right::Put),
        // Expired before `at`: not asked about. XSP: asked under its own root.
        spxw(day(2026, 1, 9), dec!(7750), Right::Put),
        xsp,
    ];
    let quotes = td.quotes_at(&book, winter()).await.unwrap();
    assert_eq!(quotes.len(), 4);
    assert!(quotes.iter().all(|q| q.as_of == winter()));
    // One request per contract that can be asked about; none for the
    // expired leg.
    assert_eq!(count(&fake, Endpoint::OptionAtTimeQuote), 4);
    assert!(raw_queries(&fake, Endpoint::OptionAtTimeQuote)
        .iter()
        .all(|q| q.contains("&strike=") && q.contains("&right=")));
}

// ------------------------------------------- contract by contract or whole

/// The first `n` contracts of the fake's Feb 20 chain at `winter()`, listed
/// through a client of their own (so nothing is cached in the one under
/// test).
async fn feb20_contracts(fake: &FakeThetaTerminal, n: usize) -> Vec<OptionContract> {
    let expiry = ChainExpiry {
        expiry: feb20(),
        root: "SPXW".into(),
        settlement: Settlement::Pm,
        kind: ExpiryKind::Weekly,
    };
    let chain = client(fake, GreeksMode::Computed)
        .chain_at("SPX", &expiry, None, winter())
        .await
        .unwrap();
    assert!(chain.len() >= n, "the fake's chain has {}", chain.len());
    fake.clear_requests();
    chain.into_iter().take(n).map(|q| q.contract).collect()
}

fn singly(fake: &FakeThetaTerminal, endpoint: Endpoint) -> usize {
    raw_queries(fake, endpoint)
        .iter()
        .filter(|q| q.contains("&strike="))
        .count()
}

/// The measured trade: a past day's whole expiry takes seconds on a real
/// terminal and one contract's quote tens of milliseconds, so up to
/// `QUOTES_SINGLY_MAX` wanted contracts are asked one by one, and one more
/// makes it a single whole-expiry request.
#[tokio::test]
async fn a_group_is_asked_contract_by_contract_up_to_the_bound_and_whole_above_it() {
    let fake = FakeThetaTerminal::start().await;
    let book = feb20_contracts(&fake, QUOTES_SINGLY_MAX + 1).await;

    let td = client(&fake, GreeksMode::Computed);
    let at_bound = td
        .quotes_at(&book[..QUOTES_SINGLY_MAX], winter())
        .await
        .unwrap();
    assert_eq!(at_bound.len(), QUOTES_SINGLY_MAX);
    assert_eq!(count(&fake, Endpoint::OptionAtTimeQuote), QUOTES_SINGLY_MAX);
    assert_eq!(
        singly(&fake, Endpoint::OptionAtTimeQuote),
        QUOTES_SINGLY_MAX
    );

    fake.clear_requests();
    let td = client(&fake, GreeksMode::Computed);
    let above = td.quotes_at(&book, winter()).await.unwrap();
    assert_eq!(above.len(), QUOTES_SINGLY_MAX + 1);
    assert_eq!(count(&fake, Endpoint::OptionAtTimeQuote), 1);
    assert_eq!(singly(&fake, Endpoint::OptionAtTimeQuote), 0);
    // Either way the same quotes.
    assert_eq!(above[..QUOTES_SINGLY_MAX], at_bound[..]);
}

/// The greeks have their own, smaller bound (one contract's historical
/// greeks is slower than its quote): between the two, the quotes go one by
/// one and the greeks whole.
#[tokio::test]
async fn the_greeks_go_whole_sooner_than_the_quotes() {
    let fake = FakeThetaTerminal::start().await;
    let book = feb20_contracts(&fake, GREEKS_SINGLY_MAX + 1).await;

    let td = client(&fake, GreeksMode::ThetaData);
    let few = td
        .quotes_at(&book[..GREEKS_SINGLY_MAX], winter())
        .await
        .unwrap();
    assert!(few.iter().all(|q| q.greeks_hint.is_some()));
    assert_eq!(
        singly(&fake, Endpoint::OptionHistoryGreeksFirstOrder),
        GREEKS_SINGLY_MAX
    );
    assert_eq!(
        count(&fake, Endpoint::OptionHistoryGreeksFirstOrder),
        GREEKS_SINGLY_MAX
    );
    // The tier was unknown: the six requests spent ONE refused `/all`
    // between them, not one each.
    assert_eq!(count(&fake, Endpoint::OptionHistoryGreeksAll), 1);

    fake.clear_requests();
    let td = client(&fake, GreeksMode::ThetaData);
    let more = td.quotes_at(&book, winter()).await.unwrap();
    assert!(more.iter().all(|q| q.greeks_hint.is_some()));
    assert_eq!(singly(&fake, Endpoint::OptionAtTimeQuote), book.len());
    assert_eq!(count(&fake, Endpoint::OptionHistoryGreeksFirstOrder), 1);
    assert_eq!(singly(&fake, Endpoint::OptionHistoryGreeksFirstOrder), 0);
    // The same hints whichever way they were asked.
    assert_eq!(more[..GREEKS_SINGLY_MAX], few[..]);
}

/// A contract the terminal has nothing for (472 on its own request) is
/// simply not quoted; the rest of the book is.
#[tokio::test]
async fn a_contract_with_no_data_is_skipped_and_the_others_are_quoted() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake, GreeksMode::ThetaData);
    let real = spxw(feb20(), dec!(7750), Right::Put);
    let unknown = spxw(feb20(), dec!(1234.5), Right::Put);
    let quotes = td
        .quotes_at(&[real.clone(), unknown], winter())
        .await
        .unwrap();
    assert_eq!(quotes.len(), 1);
    assert_eq!(quotes[0].contract, real);
    assert!(quotes[0].greeks_hint.is_some());
    assert_eq!(count(&fake, Endpoint::OptionAtTimeQuote), 2);
}

/// A terminal that ignored `strike`/`right` would answer every single
/// request with the whole expiry: each answer still quotes only the contract
/// it was asked for, so the book is quoted once, not once per request.
#[tokio::test]
async fn a_single_contract_answer_only_ever_quotes_that_contract() {
    let server = MockServer::start().await;
    let row =
        |bid: f64| json!([{"bid": bid, "ask": bid + 1.0, "timestamp": "2026-01-15T09:59:58.000"}]);
    let entry = |strike: f64, right: &str, bid: f64| {
        json!({
            "contract": {"symbol": "SPXW", "expiration": "2026-02-20", "strike": strike, "right": right},
            "data": row(bid),
        })
    };
    Mock::given(path("/v3/option/at_time/quote"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "response": [
                entry(7750.0, "PUT", 10.0),
                entry(7800.0, "CALL", 20.0),
                entry(7900.0, "CALL", 30.0),
            ]
        })))
        .mount(&server)
        .await;
    let book = [
        spxw(feb20(), dec!(7750), Right::Put),
        spxw(feb20(), dec!(7800), Right::Call),
    ];
    let quotes = wire_client(&server)
        .quotes_at(&book, winter())
        .await
        .unwrap();
    assert_eq!(quotes.len(), 2);
    let bid_of = |c: &OptionContract| {
        quotes
            .iter()
            .find(|q| q.contract == *c)
            .and_then(|q| q.bid)
            .unwrap()
    };
    assert_eq!(bid_of(&book[0]), dec!(10));
    assert_eq!(bid_of(&book[1]), dec!(20));
}

#[tokio::test]
async fn a_book_with_nothing_to_ask_is_empty_without_a_request() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake, GreeksMode::Computed);
    let expired = spxw(day(2026, 1, 9), dec!(7750), Right::Put);
    assert!(td.quotes_at(&[expired], winter()).await.unwrap().is_empty());
    assert!(td.quotes_at(&[], winter()).await.unwrap().is_empty());
    assert!(fake.requests().is_empty());
    // An XSP leg is something to ask: one contract, under its own root.
    let mut xsp = spxw(feb20(), dec!(775), Right::Put);
    xsp.underlying = "XSP".into();
    xsp.root = "XSP".into();
    assert_eq!(td.quotes_at(&[xsp], winter()).await.unwrap().len(), 1);
    assert!(raw_queries(&fake, Endpoint::OptionAtTimeQuote)[0]
        .starts_with("symbol=XSP&expiration=20260220&strike=775.000&right=put"));
    let listed = td.expirations_at("XSP", winter()).await.unwrap();
    assert!(listed.iter().all(|e| e.root == "XSP"));
}

// ------------------------------------------------------------- listing

#[tokio::test]
async fn the_listing_is_one_request_for_both_roots_and_matches_the_fixture() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake, GreeksMode::Computed);
    let listed = td.expirations_at("SPX", winter()).await.unwrap();

    assert_eq!(
        raw_queries(&fake, Endpoint::OptionListContractsQuote),
        vec!["symbol=SPX,SPXW&date=20260115&format=json".to_string()]
    );
    let want: Vec<(NaiveDate, String, Settlement)> = fake
        .fixture()
        .listed_expirations(day(2026, 1, 15))
        .into_iter()
        .map(|e| (e.expiry, e.root, e.settlement))
        .collect();
    let mut got: Vec<(NaiveDate, String, Settlement)> = listed
        .iter()
        .map(|e| (e.expiry, e.root.clone(), e.settlement))
        .collect();
    got.sort();
    let mut want = want;
    want.sort();
    assert_eq!(got, want);
    assert!(listed.iter().all(|e| e.expiry >= day(2026, 1, 15)));
}

#[tokio::test]
async fn a_past_listing_is_cached_but_todays_is_not() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake, GreeksMode::Computed);
    let a = td.expirations_at("SPX", winter()).await.unwrap();
    let b = td
        .expirations_at("SPX", winter() + chrono::Duration::hours(2))
        .await
        .unwrap();
    assert_eq!(a, b);
    assert_eq!(count(&fake, Endpoint::OptionListContractsQuote), 1);

    // Another day is another request.
    td.expirations_at("SPX", utc(2026, 1, 16, 15, 0, 0))
        .await
        .unwrap();
    assert_eq!(count(&fake, Endpoint::OptionListContractsQuote), 2);

    // Today's listing is still being built: never kept.
    td.expirations_at("SPX", fake_now()).await.unwrap();
    td.expirations_at("SPX", fake_now()).await.unwrap();
    assert_eq!(count(&fake, Endpoint::OptionListContractsQuote), 4);
}

#[tokio::test]
async fn a_refused_comma_form_falls_back_to_one_request_per_root() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake, GreeksMode::Computed);
    let want = td.expirations_at("SPX", winter()).await.unwrap();

    let fake = FakeThetaTerminal::start().await;
    fake.fail_times(Endpoint::OptionListContractsQuote, Failure::Status(473), 1);
    let td = client(&fake, GreeksMode::Computed);
    let got = td.expirations_at("SPX", winter()).await.unwrap();
    assert_eq!(got, want);
    assert_eq!(
        raw_queries(&fake, Endpoint::OptionListContractsQuote),
        vec![
            "symbol=SPX,SPXW&date=20260115&format=json".to_string(),
            "symbol=SPX&date=20260115&format=json".to_string(),
            "symbol=SPXW&date=20260115&format=json".to_string(),
        ]
    );
}

/// A terminal that answers the dated contract list with `rows` verbatim.
async fn list_server(rows: serde_json::Value) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(path("/v3/option/list/contracts/quote"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            json!({ "response": rows }).to_string().into_bytes(),
            "application/json",
        ))
        .mount(&server)
        .await;
    server
}

fn wire_client(server: &MockServer) -> ThetaData {
    ThetaData::with_clock(
        ThetaDataConfig::new(&format!("{}/v3", server.uri()))
            .unwrap()
            .with_retries(1, Duration::from_millis(1), Duration::from_millis(2)),
        Arc::new(FixedClock(fake_now())),
    )
}

#[tokio::test]
async fn the_listing_drops_the_expired_takes_settlement_from_the_root_and_dedups() {
    let rows = json!([
        {"symbol": "SPXW", "strike": 7000.000, "expiration": "2026-01-02", "right": "CALL"},
        {"symbol": "SPXW", "strike": 7000.000, "expiration": "2026-01-15", "right": "CALL"},
        {"symbol": "SPXW", "strike": 7025.000, "expiration": "2026-01-15", "right": "PUT"},
        {"symbol": "SPXW", "strike": 7000.000, "expiration": "2026-01-16", "right": "CALL"},
        {"symbol": "SPXW", "strike": 7000.000, "expiration": "2026-01-19", "right": "CALL"},
        {"symbol": "SPX", "strike": 7000.000, "expiration": "2026-01-16", "right": "PUT"},
        {"symbol": "SPXQ", "strike": 7000.000, "expiration": "2026-01-23", "right": "PUT"},
    ]);
    let server = list_server(rows).await;
    let listed = wire_client(&server)
        .expirations_at("SPX", winter())
        .await
        .unwrap();
    let got: Vec<(NaiveDate, &str, Settlement, ExpiryKind)> = listed
        .iter()
        .map(|e| (e.expiry, e.root.as_str(), e.settlement, e.kind))
        .collect();
    assert_eq!(
        got,
        vec![
            (day(2026, 1, 15), "SPXW", Settlement::Pm, ExpiryKind::Daily),
            // A monthly AM root and the weekly of the same date are two.
            (day(2026, 1, 16), "SPX", Settlement::Am, ExpiryKind::Monthly),
            (day(2026, 1, 16), "SPXW", Settlement::Pm, ExpiryKind::Weekly),
            // Monday 19 Jan: the MLK holiday is not special to a root list.
            (day(2026, 1, 19), "SPXW", Settlement::Pm, ExpiryKind::Daily),
        ]
    );
}

#[tokio::test]
async fn an_empty_listing_is_no_history_naming_the_day() {
    let server = list_server(json!([])).await;
    let err = wire_client(&server)
        .expirations_at("SPX", winter())
        .await
        .unwrap_err();
    assert!(err.is_no_history(), "{err}");
    assert_eq!(
        err.to_string(),
        "thetadata: no historical data: no listed SPX options on 2026-01-15"
    );
}

// --------------------------------------------------------------- chain

#[tokio::test]
async fn the_chain_is_one_whole_expiry_request_and_then_answers_the_books_legs() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake, GreeksMode::Computed);
    let c = spxw(feb20(), dec!(7750), Right::Put);
    let expiry = ChainExpiry {
        expiry: feb20(),
        root: "SPXW".into(),
        settlement: Settlement::Pm,
        kind: ExpiryKind::Weekly,
    };
    let chain = td.chain_at("SPX", &expiry, None, winter()).await.unwrap();
    // No strike, no right: the whole expiry in one request.
    assert_eq!(
        raw_queries(&fake, Endpoint::OptionAtTimeQuote),
        vec![
            "symbol=SPXW&expiration=20260220&start_date=20260115&end_date=20260115\
             &time_of_day=10:00:00.000&format=json"
                .to_string()
        ]
    );
    assert!(chain.len() > 50);
    assert!(chain.iter().all(|q| q.as_of == winter()));
    assert!(chain.windows(2).all(|w| w[0].contract <= w[1].contract));
    let ours = chain.iter().find(|q| q.contract == c).unwrap();
    assert_eq!(
        *ours,
        expected(&fixture_quote(&fake, &c, winter()), winter())
    );
    assert!(chain.iter().all(|q| q.contract.settlement == Settlement::Pm
        && q.volume.is_none()
        && q.open_interest.is_none()));

    // The whole expiry is in the cache now, so a leg of it costs nothing —
    // and reads exactly what the chain showed.
    let quotes = td
        .quotes_at(std::slice::from_ref(&c), winter())
        .await
        .unwrap();
    assert_eq!(count(&fake, Endpoint::OptionAtTimeQuote), 1);
    assert_eq!(quotes[0], *ours);
}

/// The other order: a leg's single-contract answer is not the chain, so the
/// chain still asks for the whole expiry — once.
#[tokio::test]
async fn a_legs_answer_does_not_stand_in_for_the_chain() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake, GreeksMode::Computed);
    let c = spxw(feb20(), dec!(7750), Right::Put);
    let leg = td
        .quotes_at(std::slice::from_ref(&c), winter())
        .await
        .unwrap();
    assert_eq!(count(&fake, Endpoint::OptionAtTimeQuote), 1);
    let expiry = ChainExpiry {
        expiry: feb20(),
        root: "SPXW".into(),
        settlement: Settlement::Pm,
        kind: ExpiryKind::Weekly,
    };
    let chain = td.chain_at("SPX", &expiry, None, winter()).await.unwrap();
    assert!(chain.len() > 50);
    assert_eq!(count(&fake, Endpoint::OptionAtTimeQuote), 2);
    td.chain_at("SPX", &expiry, None, winter()).await.unwrap();
    assert_eq!(count(&fake, Endpoint::OptionAtTimeQuote), 2);
    assert_eq!(chain.iter().find(|q| q.contract == c), leg.first());
}

#[tokio::test]
async fn a_chain_of_an_expired_expiry_is_no_history_without_a_request() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake, GreeksMode::Computed);
    let expiry = ChainExpiry {
        expiry: day(2026, 1, 9),
        root: "SPXW".into(),
        settlement: Settlement::Pm,
        kind: ExpiryKind::Weekly,
    };
    let err = td
        .chain_at("SPX", &expiry, None, winter())
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "thetadata: no historical data: no SPXW 2026-01-09 quotes at 2026-01-15 10:00 New York time"
    );
    assert!(fake.requests().is_empty());
}

// --------------------------------------------------------------- cache

#[tokio::test]
async fn stepping_back_to_a_minute_does_not_ask_again() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake, GreeksMode::Computed);
    let c = spxw(feb20(), dec!(7750), Right::Put);
    let book = std::slice::from_ref(&c);
    let first = td.quotes_at(book, winter()).await.unwrap();
    let again = td.quotes_at(book, winter()).await.unwrap();
    assert_eq!(first, again);
    assert_eq!(count(&fake, Endpoint::OptionAtTimeQuote), 1);

    // An instant inside the same minute is the same minute.
    let same_minute = td
        .quotes_at(book, winter() + chrono::Duration::seconds(30))
        .await
        .unwrap();
    assert_eq!(count(&fake, Endpoint::OptionAtTimeQuote), 1);
    assert_eq!(
        same_minute[0].as_of,
        winter() + chrono::Duration::seconds(30)
    );

    td.quotes_at(book, winter() + chrono::Duration::minutes(15))
        .await
        .unwrap();
    assert_eq!(count(&fake, Endpoint::OptionAtTimeQuote), 2);
    td.quotes_at(book, winter()).await.unwrap();
    assert_eq!(count(&fake, Endpoint::OptionAtTimeQuote), 2);

    // The spot is kept the same way.
    td.spot_at("SPX", winter()).await.unwrap();
    td.spot_at("SPX", winter()).await.unwrap();
    assert_eq!(count(&fake, Endpoint::IndexAtTimePrice), 1);
}

#[tokio::test]
async fn the_cache_is_bounded() {
    let fake = FakeThetaTerminal::start().await;
    let mut cfg = config(&fake);
    cfg.history_cache_entries = 1;
    let td = ThetaData::with_clock(cfg, Arc::new(FixedClock(fake_now())));
    let c = spxw(feb20(), dec!(7750), Right::Put);
    let book = std::slice::from_ref(&c);
    let later = winter() + chrono::Duration::minutes(15);
    td.quotes_at(book, winter()).await.unwrap();
    td.quotes_at(book, later).await.unwrap();
    td.quotes_at(book, winter()).await.unwrap();
    assert_eq!(count(&fake, Endpoint::OptionAtTimeQuote), 3);
}

/// The second bound is rows, not entries: a whole expiry is many contracts,
/// so a row budget smaller than one expiry keeps none of them, however many
/// entries are free — while a single contract's answer (one row) fits.
#[tokio::test]
async fn the_cache_is_bounded_by_rows_as_well() {
    let fake = FakeThetaTerminal::start().await;
    let mut cfg = config(&fake);
    cfg.history_cache_rows = 8;
    let td = ThetaData::with_clock(cfg, Arc::new(FixedClock(fake_now())));
    let expiry = ChainExpiry {
        expiry: feb20(),
        root: "SPXW".into(),
        settlement: Settlement::Pm,
        kind: ExpiryKind::Weekly,
    };
    td.chain_at("SPX", &expiry, None, winter()).await.unwrap();
    td.chain_at("SPX", &expiry, None, winter()).await.unwrap();
    assert_eq!(
        count(&fake, Endpoint::OptionAtTimeQuote),
        2,
        "too big to keep"
    );
    // One contract's answer and the index answer (one row each) still fit.
    let c = spxw(feb20(), dec!(7750), Right::Put);
    let book = std::slice::from_ref(&c);
    td.quotes_at(book, winter()).await.unwrap();
    td.quotes_at(book, winter()).await.unwrap();
    assert_eq!(count(&fake, Endpoint::OptionAtTimeQuote), 3);
    td.spot_at("SPX", winter()).await.unwrap();
    td.spot_at("SPX", winter()).await.unwrap();
    assert_eq!(count(&fake, Endpoint::IndexAtTimePrice), 1);
}

#[tokio::test]
async fn an_error_is_never_cached() {
    let fake = FakeThetaTerminal::start().await;
    fake.fail_times(Endpoint::OptionAtTimeQuote, Failure::Status(500), 1);
    let td = client(&fake, GreeksMode::Computed);
    let c = spxw(feb20(), dec!(7750), Right::Put);
    let book = std::slice::from_ref(&c);
    let err = td.quotes_at(book, winter()).await.unwrap_err();
    assert!(
        matches!(err, MarketDataError::Http { status: 500, .. }),
        "{err}"
    );
    assert!(td.quotes_at(book, winter()).await.is_ok());
    assert_eq!(count(&fake, Endpoint::OptionAtTimeQuote), 2);
    td.quotes_at(book, winter()).await.unwrap();
    assert_eq!(count(&fake, Endpoint::OptionAtTimeQuote), 2);
}

#[tokio::test]
async fn an_empty_answer_is_not_cached_either() {
    let fake = FakeThetaTerminal::start().await;
    fake.fail_times(Endpoint::IndexAtTimePrice, Failure::EmptyResponse, 1);
    let td = client(&fake, GreeksMode::Computed);
    assert!(td
        .spot_at("SPX", winter())
        .await
        .unwrap_err()
        .is_no_history());
    assert!(td.spot_at("SPX", winter()).await.is_ok());
    assert_eq!(count(&fake, Endpoint::IndexAtTimePrice), 2);
}

// ------------------------------------------------------------- NoHistory

#[tokio::test]
async fn a_472_is_no_history_naming_the_instant_in_new_york_time() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake, GreeksMode::Computed);
    // Before Options Standard's first date (2016-01-01) a real terminal
    // refuses with a 403 ("Requesting options history requiring a
    // PROFESSIONAL subscription, …"), and so does the fake.
    let at = utc(2015, 6, 1, 14, 0, 0);
    let c = spxw(day(2015, 6, 19), dec!(2100), Right::Put);
    let err = td.quotes_at(&[c], at).await.unwrap_err();
    assert!(err.is_no_history(), "{err}");
    assert_eq!(
        err.to_string(),
        "thetadata: no historical data: your Theta Data subscription does not cover option \
         quote history at 2015-06-01 10:00 New York time — the date may be before the \
         subscription's first one"
    );
    // A refused date is not a fault of the terminal: the health stays as it was.
    assert_eq!(td.status().options_error, None);

    // Before Indices Standard's first date (2022-01-01).
    let err = td
        .spot_at("SPX", utc(2021, 6, 1, 14, 0, 0))
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "thetadata: no historical data: no SPX index level at 2021-06-01 10:00 New York time"
    );
}

#[tokio::test]
async fn a_200_with_no_rows_reads_the_same_as_a_472() {
    let fake = FakeThetaTerminal::start().await;
    fake.fail(Endpoint::OptionAtTimeQuote, Failure::EmptyResponse);
    let td = client(&fake, GreeksMode::Computed);
    let c = spxw(feb20(), dec!(7750), Right::Put);
    let err = td.quotes_at(&[c], winter()).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "thetadata: no historical data: no option quotes at 2026-01-15 10:00 New York time"
    );
}

#[tokio::test]
async fn a_refusal_on_the_index_names_the_subscription() {
    let fake = FakeThetaTerminal::start().await;
    fake.set_indices_tier(IndicesTier::None);
    let td = client(&fake, GreeksMode::Computed);
    let err = td.spot_at("SPX", winter()).await.unwrap_err();
    assert!(err.is_no_history(), "{err}");
    assert_eq!(
        err.to_string(),
        "thetadata: no historical data: your Theta Data subscription does not cover SPX \
         index history at 2026-01-15 10:00 New York time — the date may be before the \
         subscription's first one"
    );
}

/// The vendor documents 471 for a refusal; a real terminal sends 403. Both
/// are "no history", in the same words.
#[tokio::test]
async fn a_403_or_a_471_on_option_quotes_is_no_history_too() {
    for status in [403, 471] {
        let fake = FakeThetaTerminal::start().await;
        fake.fail(Endpoint::OptionAtTimeQuote, Failure::Status(status));
        let td = client(&fake, GreeksMode::Computed);
        let c = spxw(feb20(), dec!(7750), Right::Put);
        let err = td.quotes_at(&[c], winter()).await.unwrap_err();
        assert!(err.is_no_history(), "{status}: {err}");
        assert_eq!(
            err.to_string(),
            "thetadata: no historical data: your Theta Data subscription does not cover \
             option quote history at 2026-01-15 10:00 New York time — the date may be before \
             the subscription's first one"
        );
    }
}

#[tokio::test]
async fn other_failures_pass_through_and_a_dead_terminal_marks_the_health() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake, GreeksMode::Computed);
    fake.fail(Endpoint::IndexAtTimePrice, Failure::Status(474));
    let err = td.spot_at("SPX", winter()).await.unwrap_err();
    assert!(
        matches!(err, MarketDataError::Http { status: 474, .. }),
        "{err}"
    );
    assert!(matches!(HistorySource::health(&td), Health::Degraded(_)));
    fake.clear_failures();
    td.spot_at("SPX", winter()).await.unwrap();
    assert_eq!(HistorySource::health(&td), Health::Ready);
}

#[tokio::test]
async fn a_day_with_no_data_does_not_degrade_the_provider() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake, GreeksMode::Computed);
    td.spot_at("SPX", utc(2021, 6, 1, 14, 0, 0))
        .await
        .unwrap_err();
    assert_eq!(HistorySource::health(&td), Health::Ready);
    assert_eq!(td.earliest(), None);
}

// ------------------------------------------------------------ close_on

#[tokio::test]
async fn the_close_is_the_eod_close_and_a_closed_day_is_none() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake, GreeksMode::Computed);

    let close = td.close_on("SPX", day(2026, 1, 14)).await.unwrap().unwrap();
    let want = level(&fake, close_instant(day(2026, 1, 14)).with_timezone(&Utc));
    assert_relative_eq!(close, f64::try_from(want).unwrap(), epsilon = 1e-9);
    assert_eq!(
        raw_queries(&fake, Endpoint::IndexHistoryEod),
        vec!["symbol=SPX&start_date=20260114&end_date=20260114&format=json".to_string()]
    );
    // Kept: the second ask is free.
    td.close_on("SPX", day(2026, 1, 14)).await.unwrap();
    assert_eq!(count(&fake, Endpoint::IndexHistoryEod), 1);

    // Saturday and the MLK holiday: no row, and no request.
    assert_eq!(td.close_on("SPX", day(2026, 1, 17)).await.unwrap(), None);
    assert_eq!(td.close_on("SPX", day(2026, 1, 19)).await.unwrap(), None);
    assert_eq!(count(&fake, Endpoint::IndexHistoryEod), 1);

    // A session whose report cannot exist yet (tomorrow): None, no request.
    assert_eq!(td.close_on("SPX", day(2026, 9, 1)).await.unwrap(), None);
    assert_eq!(count(&fake, Endpoint::IndexHistoryEod), 1);
    // A trading day the terminal has no report for: 472 → None, not kept.
    fake.fail_times(Endpoint::IndexHistoryEod, Failure::Status(472), 1);
    assert_eq!(td.close_on("SPX", day(2026, 1, 13)).await.unwrap(), None);
    assert_eq!(count(&fake, Endpoint::IndexHistoryEod), 2);
    assert!(td
        .close_on("SPX", day(2026, 1, 13))
        .await
        .unwrap()
        .is_some());
    assert_eq!(count(&fake, Endpoint::IndexHistoryEod), 3);

    // XSP's close is its own, kept apart from SPX's.
    let xsp = td.close_on("XSP", day(2026, 1, 14)).await.unwrap().unwrap();
    let want = fake
        .fixture()
        .history_spot_of("XSP", close_instant(day(2026, 1, 14)).with_timezone(&Utc))
        .unwrap();
    assert_relative_eq!(xsp, want, epsilon = 1e-9);
}

/// Today's EOD report is generated at 17:15 New York. Before it, whatever a
/// terminal might answer for today is not the close — and a close is kept
/// forever — so it is not asked at all; after it, it is asked and kept.
#[tokio::test]
async fn todays_close_is_not_asked_before_the_report_and_kept_after_it() {
    let server = MockServer::start().await;
    // A terminal that would answer a same-day row (a provisional level).
    Mock::given(path("/v3/index/history/eod"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"response": [{
                "close": 7712.34, "open": 7700.0,
                "last_trade": "2026-08-31T15:00:00", "created": "2026-08-31T15:00:01.000"
            }]})),
        )
        .mount(&server)
        .await;
    let eod_requests = || async {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/v3/index/history/eod")
            .count()
    };
    let client_at = |at: DateTime<Utc>| {
        ThetaData::with_clock(
            ThetaDataConfig::default().with_base_url(server.uri()),
            Arc::new(FixedClock(at)),
        )
    };
    let today = day(2026, 8, 31);

    // Monday 15:30 New York: the session is over, the report is not out.
    let td = client_at(utc(2026, 8, 31, 19, 30, 0));
    assert_eq!(td.close_on("SPX", today).await.unwrap(), None);
    assert_eq!(eod_requests().await, 0, "not asked before 17:15");

    // 17:30 New York: asked once, then kept.
    let td = client_at(utc(2026, 8, 31, 21, 30, 0));
    assert_relative_eq!(
        td.close_on("SPX", today).await.unwrap().unwrap(),
        7712.34,
        epsilon = 1e-9
    );
    td.close_on("SPX", today).await.unwrap();
    assert_eq!(eod_requests().await, 1);
}

// -------------------------------------------------------------- greeks

#[tokio::test]
async fn computed_mode_asks_for_no_history_greeks() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake, GreeksMode::Computed);
    let c = spxw(feb20(), dec!(7750), Right::Put);
    let quotes = td.quotes_at(&[c], winter()).await.unwrap();
    assert!(quotes[0].greeks_hint.is_none());
    assert_eq!(count(&fake, Endpoint::OptionHistoryGreeksAll), 0);
    assert_eq!(count(&fake, Endpoint::OptionHistoryGreeksFirstOrder), 0);
}

#[tokio::test]
async fn thetadata_mode_on_standard_reads_first_order_after_one_wasted_all() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake, GreeksMode::ThetaData);
    let c = spxw(feb20(), dec!(7750), Right::Put);
    let quotes = td
        .quotes_at(std::slice::from_ref(&c), winter())
        .await
        .unwrap();

    let want_query = "symbol=SPXW&expiration=20260220&strike=7750.000&right=put\
                      &date=20260115&interval=1m\
                      &start_time=10:00:00.000&end_time=10:00:00.000&format=json";
    assert_eq!(
        raw_queries(&fake, Endpoint::OptionHistoryGreeksFirstOrder),
        vec![want_query.to_string()]
    );
    assert_eq!(count(&fake, Endpoint::OptionHistoryGreeksAll), 1);

    let h = fixture_quote(&fake, &c, winter()).greeks_hint.unwrap();
    let got = quotes[0].greeks_hint.expect("a hint");
    assert_relative_eq!(got.delta.unwrap(), h.delta.unwrap(), max_relative = 1e-12);
    assert_relative_eq!(
        got.theta.unwrap(),
        h.theta.unwrap() / 365.0,
        max_relative = 1e-12
    );
    assert_relative_eq!(
        got.vega.unwrap(),
        h.vega.unwrap() / 100.0,
        max_relative = 1e-12
    );
    assert_eq!(got.gamma, None, "gamma is Options Pro's");
    // Prices are untouched by the greeks.
    assert_eq!(
        (quotes[0].bid, quotes[0].ask),
        (
            expected(&fixture_quote(&fake, &c, winter()), winter()).bid,
            expected(&fixture_quote(&fake, &c, winter()), winter()).ask
        )
    );

    // A history refusal never touches the live tier (it may only be the
    // date) — but `all` refused and first_order answering the same request
    // with rows is enough for history itself to stop asking `all`.
    assert_eq!(td.status().greeks_tier, None);
    td.quotes_at(
        std::slice::from_ref(&c),
        winter() + chrono::Duration::minutes(15),
    )
    .await
    .unwrap();
    assert_eq!(count(&fake, Endpoint::OptionHistoryGreeksAll), 1);
    assert_eq!(count(&fake, Endpoint::OptionHistoryGreeksFirstOrder), 2);
    assert_eq!(td.status().greeks_tier, None);
    // A live answer teaches the tier itself, and history follows it.
    let live = spxw(day(2026, 9, 18), dec!(7750), Right::Put);
    wingspan_marketdata::OptionQuoteSource::quotes(&td, &[live])
        .await
        .unwrap();
    assert_eq!(
        td.status().greeks_tier,
        Some(wingspan_marketdata::GreeksTier::FirstOrder)
    );
    td.quotes_at(&[c], winter() + chrono::Duration::minutes(30))
        .await
        .unwrap();
    assert_eq!(count(&fake, Endpoint::OptionHistoryGreeksAll), 1);
    assert_eq!(count(&fake, Endpoint::OptionHistoryGreeksFirstOrder), 3);
}

/// History's "skip `/all`" memo is history's alone: travelling first on an
/// Options Pro subscription to a date whose `/all` is refused must not cost
/// the live greeks their gamma.
#[tokio::test]
async fn what_history_learns_never_reaches_the_live_tier() {
    let fake = FakeThetaTerminal::start().await;
    fake.set_options_tier(OptionsTier::Pro);
    let td = client(&fake, GreeksMode::ThetaData);
    fake.fail_times(Endpoint::OptionHistoryGreeksAll, Failure::Status(403), 1);
    let past = spxw(feb20(), dec!(7750), Right::Put);
    let quotes = td
        .quotes_at(std::slice::from_ref(&past), winter())
        .await
        .unwrap();
    assert_eq!(quotes[0].greeks_hint.unwrap().gamma, None);
    assert_eq!(td.status().greeks_tier, None);

    // Live asks `/all` as if nothing had happened, and learns Pro...
    let live = spxw(day(2026, 9, 18), dec!(7750), Right::Put);
    let quotes = wingspan_marketdata::OptionQuoteSource::quotes(&td, &[live])
        .await
        .unwrap();
    assert!(quotes[0].greeks_hint.unwrap().gamma.is_some());
    assert_eq!(
        td.status().greeks_tier,
        Some(wingspan_marketdata::GreeksTier::All)
    );
    // ...after which history asks `/all` again too.
    let quotes = td
        .quotes_at(&[past], winter() + chrono::Duration::minutes(15))
        .await
        .unwrap();
    assert!(quotes[0].greeks_hint.unwrap().gamma.is_some());
}

/// On Options Pro a history `/greeks/all` 471 (a date before the Pro first
/// date, say) answers that call from first_order, without gamma — and must
/// not downgrade the live tier: live gamma stays Theta Data's.
#[tokio::test]
async fn a_history_greeks_all_471_does_not_take_live_gamma_away() {
    let fake = FakeThetaTerminal::start().await;
    fake.set_options_tier(OptionsTier::Pro);
    let td = client(&fake, GreeksMode::ThetaData);
    let live = spxw(day(2026, 9, 18), dec!(7750), Right::Put);
    let quotes = wingspan_marketdata::OptionQuoteSource::quotes(&td, std::slice::from_ref(&live))
        .await
        .unwrap();
    assert!(quotes[0].greeks_hint.unwrap().gamma.is_some());
    assert_eq!(
        td.status().greeks_tier,
        Some(wingspan_marketdata::GreeksTier::All)
    );

    fake.fail(Endpoint::OptionHistoryGreeksAll, Failure::Status(471));
    let past = spxw(feb20(), dec!(7750), Right::Put);
    let quotes = td.quotes_at(&[past], winter()).await.unwrap();
    let hint = quotes[0]
        .greeks_hint
        .expect("first_order answered the call");
    assert_eq!(hint.gamma, None);
    assert!(hint.delta.is_some());
    assert_eq!(
        td.status().greeks_tier,
        Some(wingspan_marketdata::GreeksTier::All),
        "the live tier is untouched"
    );

    let before = count(&fake, Endpoint::OptionSnapshotGreeksAll);
    let quotes = wingspan_marketdata::OptionQuoteSource::quotes(&td, &[live])
        .await
        .unwrap();
    assert!(quotes[0].greeks_hint.unwrap().gamma.is_some());
    assert_eq!(count(&fake, Endpoint::OptionSnapshotGreeksAll), before + 1);
    assert_eq!(count(&fake, Endpoint::OptionSnapshotGreeksFirstOrder), 0);
}

#[tokio::test]
async fn pro_gets_gamma_and_the_greeks_are_kept_with_the_quotes() {
    let fake = FakeThetaTerminal::start().await;
    fake.set_options_tier(OptionsTier::Pro);
    let td = client(&fake, GreeksMode::ThetaData);
    let c = spxw(feb20(), dec!(7750), Right::Call);
    let quotes = td
        .quotes_at(std::slice::from_ref(&c), winter())
        .await
        .unwrap();
    let h = fixture_quote(&fake, &c, winter()).greeks_hint.unwrap();
    let got = quotes[0].greeks_hint.unwrap();
    assert_relative_eq!(got.gamma.unwrap(), h.gamma.unwrap(), max_relative = 1e-12);
    assert_eq!(count(&fake, Endpoint::OptionHistoryGreeksAll), 1);

    td.quotes_at(&[c], winter()).await.unwrap();
    assert_eq!(count(&fake, Endpoint::OptionHistoryGreeksAll), 1);
    assert_eq!(count(&fake, Endpoint::OptionAtTimeQuote), 1);
}

#[tokio::test]
async fn failing_history_greeks_leave_the_quotes_and_one_sentence() {
    let fake = FakeThetaTerminal::start().await;
    fake.fail(
        Endpoint::OptionHistoryGreeksFirstOrder,
        Failure::Status(500),
    );
    let td = client(&fake, GreeksMode::ThetaData);
    let c = spxw(feb20(), dec!(7750), Right::Put);
    let quotes = td
        .quotes_at(std::slice::from_ref(&c), winter())
        .await
        .unwrap();
    assert_eq!(quotes.len(), 1);
    assert!(quotes[0].greeks_hint.is_none());
    assert!(quotes[0].bid.is_some() || quotes[0].ask.is_some());
    match HistorySource::health(&td) {
        Health::Degraded(why) => assert!(
            why.starts_with("greeks are computed by Wingspan: "),
            "{why}"
        ),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_history_greeks_471_does_not_give_up_the_live_greeks() {
    let fake = FakeThetaTerminal::start().await;
    fake.set_options_tier(OptionsTier::Value);
    let td = client(&fake, GreeksMode::ThetaData);
    let c = spxw(feb20(), dec!(7750), Right::Put);
    let quotes = td.quotes_at(&[c], winter()).await.unwrap();
    assert!(quotes[0].greeks_hint.is_none());
    let status = td.status();
    assert!(
        status
            .greeks_error
            .as_deref()
            .is_some_and(|e| e.contains("subscription")),
        "{:?}",
        status.greeks_error
    );
    // Only a live 471 makes the tier `unavailable` (the date may merely be
    // before the subscription's first one).
    assert_ne!(
        status.greeks_tier,
        Some(wingspan_marketdata::GreeksTier::Unavailable)
    );
}

// ------------------------------------------------------ the adapter

#[tokio::test]
async fn a_snapshot_resolved_from_the_terminal_at_a_past_instant_equals_the_fixtures() {
    let fake = FakeThetaTerminal::start().await;
    let td = Arc::new(client(&fake, GreeksMode::Computed));
    let mut registry = ProviderRegistry::new();
    registry.history(td.clone());
    assert_eq!(registry.history_names(), vec![provider::THETADATA]);
    assert_eq!(registry.history_earliest(), None);

    let book = vec![
        spxw(feb20(), dec!(7750), Right::Put),
        spxw(feb20(), dec!(7800), Right::Call),
        spxw(day(2026, 3, 20), dec!(7500), Right::Put),
    ];
    let chain = registry.history_chain_at(winter()).unwrap();
    let mut request = SnapshotRequest::new("SPX", book.clone());
    request.strike_increment = None;
    let snapshot = chain.snapshot(&request).await.unwrap();

    assert_eq!(snapshot.spot_source, provider::THETADATA);
    assert_eq!(snapshot.option_source, provider::THETADATA);
    assert_eq!(snapshot.as_of, winter());
    assert_eq!(snapshot.spot.as_of, winter());
    assert_eq!(snapshot.spot.last, level(&fake, winter()));
    assert_eq!(snapshot.quotes.len(), book.len());
    for c in &book {
        let got = snapshot.quotes.iter().find(|q| q.contract == *c).unwrap();
        assert_eq!(*got, expected(&fixture_quote(&fake, c, winter()), winter()));
    }
    assert!(snapshot.quotes.iter().all(|q| q.as_of == winter()));

    // The chain listing and an expiry's chain come through the adapter too.
    let (listed, _) = chain.resolve_expirations("SPX").await;
    let (source, list) = listed.unwrap();
    assert_eq!(source, provider::THETADATA);
    assert!(list.iter().all(|e| e.expiry >= day(2026, 1, 15)));
}
