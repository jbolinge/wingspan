//! The Theta Data client on everything that is not SPX: stocks (the two
//! venues, the delayed price, the archive) and XSP on quotes of its own —
//! against the fake terminal, whose stock is ACME.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use wingspan_core::contract::{OptionContract, Right, Settlement};
use wingspan_core::market::Health;
use wingspan_marketdata::testing::thetadata::{
    fake_now, Failure, FakeTerminalConfig, FakeThetaTerminal, StocksTier,
};
use wingspan_marketdata::thetadata::GREEKS_SINGLY_MAX;
use wingspan_marketdata::{
    Endpoint, ExpiryKind, FixedClock, GreeksMode, HistorySource, OptionQuoteSource,
    ProviderRegistry, SnapshotRequest, SpotSource, ThetaData, ThetaDataConfig,
};

const DELAYED: &str = "ACME price is 15 minutes delayed (your Theta Data stock plan)";

fn day(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

/// New York is UTC-4 on every date used here.
fn ny(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, mo, d, h + 4, mi, 0).unwrap()
}

async fn fake_at(now: DateTime<Utc>, stocks_tier: StocksTier) -> FakeThetaTerminal {
    FakeThetaTerminal::start_with(FakeTerminalConfig {
        stocks_tier,
        clock: Arc::new(FixedClock(now)),
        history_anchor: Some(fake_now()),
        ..FakeTerminalConfig::default()
    })
    .await
}

fn client_at(fake: &FakeThetaTerminal, now: DateTime<Utc>) -> ThetaData {
    ThetaData::with_clock(
        ThetaDataConfig::new(&fake.base_url())
            .unwrap()
            .with_retries(0, Duration::from_millis(1), Duration::from_millis(1)),
        Arc::new(FixedClock(now)),
    )
}

fn client(fake: &FakeThetaTerminal) -> ThetaData {
    client_at(fake, fake_now())
}

fn option(symbol: &str, root: &str, expiry: NaiveDate, strike: Decimal) -> OptionContract {
    OptionContract {
        underlying: symbol.into(),
        root: root.into(),
        expiry,
        settlement: Settlement::Pm,
        strike,
        right: Right::Put,
        multiplier: 100,
    }
}

fn queries(fake: &FakeThetaTerminal, endpoint: Endpoint) -> Vec<String> {
    fake.requests_to(endpoint)
        .into_iter()
        .map(|r| r.raw_query)
        .collect()
}

/// The fake's level of `symbol` at `at`, in cents.
fn level(fake: &FakeThetaTerminal, symbol: &str, at: DateTime<Utc>) -> Decimal {
    let level = fake.fixture().history_spot_of(symbol, at).unwrap();
    format!("{level:.2}")
        .parse::<Decimal>()
        .unwrap()
        .normalize()
}

// ------------------------------------------------------------------ live

#[tokio::test]
async fn a_value_plan_is_refused_the_real_time_venue_once_and_served_the_delayed_one() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake);
    let spot = td.spot("ACME").await.unwrap();
    let seen = ny(2026, 8, 31, 11, 45);
    assert_eq!(spot.symbol, "ACME");
    assert_eq!(spot.last, level(&fake, "ACME", seen));
    assert_eq!(spot.as_of, seen, "the row's own time");
    let close = level(&fake, "ACME", ny(2026, 8, 28, 16, 0));
    assert_eq!(spot.change, Some(spot.last - close));
    assert_eq!(SpotSource::health(&td), Health::Degraded(DELAYED.into()));
    assert_eq!(td.status().delayed_spot.as_deref(), Some(DELAYED));
    assert_eq!(
        queries(&fake, Endpoint::StockSnapshotQuote),
        [
            "symbol=ACME&venue=nqb&format=json",
            "symbol=ACME&venue=utp_cta&format=json"
        ]
    );
    assert_eq!(queries(&fake, Endpoint::StockSnapshotOhlc).len(), 2);
    assert_eq!(
        queries(&fake, Endpoint::StockHistoryEod),
        ["symbol=ACME&start_date=20260828&end_date=20260828&format=json"]
    );

    // Remembered: the refused venue and the prior close are not asked again.
    fake.clear_requests();
    td.spot("ACME").await.unwrap();
    assert_eq!(
        queries(&fake, Endpoint::StockSnapshotQuote),
        ["symbol=ACME&venue=utp_cta&format=json"]
    );
    assert_eq!(fake.requests().len(), 2);

    // An upgraded plan is noticed by a new client (what a settings change or
    // a restart builds), not by this one.
    fake.set_stocks_tier(StocksTier::Standard);
    td.spot("ACME").await.unwrap();
    assert!(td.status().delayed_spot.is_some());
    let td = client(&fake);
    assert_eq!(td.spot("ACME").await.unwrap().last, dec!(187.5));
    assert_eq!(SpotSource::health(&td), Health::Ready);
}

#[tokio::test]
async fn a_standard_plan_gets_the_real_time_mid_and_nothing_to_say() {
    let fake = fake_at(fake_now(), StocksTier::Standard).await;
    let td = client(&fake);
    let spot = td.spot("ACME").await.unwrap();
    assert_eq!((spot.last, spot.as_of), (dec!(187.5), fake_now()));
    assert_eq!(SpotSource::health(&td), Health::Ready);
    for endpoint in [Endpoint::StockSnapshotQuote, Endpoint::StockSnapshotOhlc] {
        assert_eq!(
            queries(&fake, endpoint),
            ["symbol=ACME&venue=nqb&format=json"]
        );
    }
}

/// It is not known whether a Value terminal refuses `nqb` or answers it late:
/// the second must read the same to the user.
#[tokio::test]
async fn a_late_row_from_the_real_time_venue_is_a_delayed_price_by_its_age() {
    let fake = FakeThetaTerminal::start().await;
    fake.set_delayed_nqb(true);
    let td = client(&fake);
    let spot = td.spot("ACME").await.unwrap();
    assert_eq!(spot.as_of, ny(2026, 8, 31, 11, 45));
    assert_eq!(SpotSource::health(&td), Health::Degraded(DELAYED.into()));
    assert_eq!(
        queries(&fake, Endpoint::StockSnapshotQuote),
        ["symbol=ACME&venue=nqb&format=json"]
    );
}

#[tokio::test]
async fn after_hours_the_absurd_quote_gives_way_to_the_days_last_trade() {
    let evening = ny(2026, 8, 31, 18, 0);
    let fake = fake_at(evening, StocksTier::Standard).await;
    let td = client_at(&fake, evening);
    let close = ny(2026, 8, 31, 16, 0);
    let spot = td.spot("ACME").await.unwrap();
    assert_eq!(spot.last, level(&fake, "ACME", close));
    assert_eq!(spot.as_of, close);
    assert_eq!(
        SpotSource::health(&td),
        Health::Ready,
        "old rows are no delay once the session is over"
    );
    // The bar has no trade: the wide mid is all there is.
    fake.fail(
        Endpoint::StockSnapshotOhlc,
        Failure::Body {
            status: 200,
            content_type: "application/json".into(),
            body: r#"{"response":[{"symbol":"ACME","close":0.0000,"timestamp":"2026-08-31T16:00:00"}]}"#
                .into(),
        },
    );
    let spot = td.spot("ACME").await.unwrap();
    assert_eq!(spot.as_of, evening);
}

#[tokio::test]
async fn half_an_answer_is_a_price_and_none_is_the_quotes_sentence() {
    let fake = fake_at(fake_now(), StocksTier::Standard).await;
    let td = client(&fake);
    for endpoint in [Endpoint::StockSnapshotQuote, Endpoint::StockSnapshotOhlc] {
        fake.fail(endpoint, Failure::Status(500));
        assert_eq!(td.spot("ACME").await.unwrap().last, dec!(187.5));
        fake.clear_failures();
    }
    fake.fail(Endpoint::StockSnapshotQuote, Failure::Status(474));
    fake.fail(Endpoint::StockSnapshotOhlc, Failure::Status(500));
    let err = td.spot("ACME").await.unwrap_err().to_string();
    assert!(err.contains("lost its connection"), "{err}");
    fake.clear_failures();
    let err = td.spot("ZZZZ").await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "thetadata has no data for the ZZZZ stock price"
    );
}

#[tokio::test]
async fn a_plan_without_stocks_says_what_is_missing_and_learns_nothing_from_it() {
    let fake = fake_at(fake_now(), StocksTier::Free).await;
    let td = client(&fake);
    let err = td.spot("ACME").await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "thetadata returned HTTP 403: your Theta Data subscription does not include stock \
         quotes (Stocks Value or better)"
    );
    assert_eq!(td.status().delayed_spot, None);
    // Refused everywhere proves nothing about the venue: asked again.
    fake.set_stocks_tier(StocksTier::Standard);
    assert_eq!(td.spot("ACME").await.unwrap().last, dec!(187.5));
    assert_eq!(SpotSource::health(&td), Health::Ready);
}

#[tokio::test]
async fn the_delayed_sentence_goes_with_the_group_not_with_xsps_level() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake);
    td.spot("ACME").await.unwrap();
    assert_eq!(td.spot("XSP").await.unwrap().last, dec!(775.03));
    assert!(td.status().delayed_spot.is_some(), "not XSP's to clear");
    // The archive is not delayed.
    assert_eq!(HistorySource::health(&td), Health::Ready);
    td.spot("SPX").await.unwrap();
    assert_eq!(SpotSource::health(&td), Health::Ready);
}

#[tokio::test]
async fn a_share_class_is_dotted_as_a_stock_and_joined_as_an_option_root() {
    let fake = fake_at(fake_now(), StocksTier::Standard).await;
    let td = client(&fake);
    assert!(td.spot("BRKB").await.is_err(), "the fake has no BRK.B");
    assert!(td.expirations("BRKB").await.is_err());
    assert_eq!(
        queries(&fake, Endpoint::StockSnapshotQuote),
        ["symbol=BRK.B&venue=nqb&format=json"]
    );
    assert_eq!(
        queries(&fake, Endpoint::OptionListExpirations),
        ["symbol=BRKB&format=json"]
    );
}

// ------------------------------------------------- no other symbol, ever

#[tokio::test]
async fn an_equity_request_never_puts_another_symbol_on_the_wire() {
    let fake = FakeThetaTerminal::start().await;
    let td = ThetaData::with_clock(
        ThetaDataConfig::new(&fake.base_url())
            .unwrap()
            .with_greeks(GreeksMode::ThetaData),
        Arc::new(FixedClock(fake_now())),
    );
    let at = ny(2026, 8, 27, 12, 0);
    td.spot("ACME").await.unwrap();
    let listed = td.expirations("ACME").await.unwrap();
    assert!(listed
        .iter()
        .all(|e| e.root == "ACME" && e.settlement == Settlement::Pm));
    let monthly = listed
        .iter()
        .find(|e| e.expiry == day(2026, 9, 18))
        .unwrap();
    assert_eq!(monthly.kind, ExpiryKind::Monthly);
    let chain = td.chain("ACME", monthly, None).await.unwrap();
    assert!(chain.iter().any(|q| q.contract.strike == dec!(187.5)));
    let leg = option("ACME", "ACME", day(2026, 9, 18), dec!(175));
    let quoted = td.quotes(std::slice::from_ref(&leg)).await.unwrap();
    assert_eq!(quoted[0].contract, leg);
    assert_eq!(
        quoted[0].mark,
        fake.fixture().quote_at(&leg, fake_now()).mark
    );
    td.spot_at("ACME", at).await.unwrap();
    td.expirations_at("ACME", at).await.unwrap();
    td.chain_at("ACME", monthly, None, at).await.unwrap();
    td.quotes_at(&[leg], at).await.unwrap();
    td.close_on("ACME", day(2026, 8, 27)).await.unwrap();
    let symbols: BTreeSet<String> = fake
        .requests()
        .iter()
        .flat_map(|r| r.query.clone())
        .filter(|(k, _)| k == "symbol")
        .map(|(_, v)| v)
        .collect();
    assert_eq!(symbols, BTreeSet::from(["ACME".to_string()]));
}

// ------------------------------------------------------------------- XSP

#[tokio::test]
async fn xsp_is_quoted_on_its_own_beside_spx() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake);
    let expiry = day(2026, 9, 18);
    let xsp = option("XSP", "XSP", expiry, dec!(775));
    let spxw = option("SPX", "SPXW", expiry, dec!(7750));
    let quotes = td.quotes(&[xsp.clone(), spxw]).await.unwrap();
    assert_eq!(quotes.len(), 2);
    let own = quotes.iter().find(|q| q.contract == xsp).unwrap();
    assert_eq!(own.mark, fake.fixture().quote_at(&xsp, fake_now()).mark);
    let listed = td.expirations("XSP").await.unwrap();
    let monthly = listed.iter().find(|e| e.expiry == expiry).unwrap();
    assert_eq!(
        (monthly.root.as_str(), monthly.kind),
        ("XSP", ExpiryKind::Monthly)
    );
    let chain = td.chain("XSP", monthly, None).await.unwrap();
    assert!(chain
        .iter()
        .all(|q| q.volume.is_some() && q.open_interest.is_some()));
}

/// XSP can always be priced off SPXW, so a plan (or a terminal) without it
/// costs an SPX book nothing but XSP's own quotes.
#[tokio::test]
async fn a_refused_xsp_costs_only_its_own_quotes_and_no_health() {
    let fake = FakeThetaTerminal::start().await;
    fake.refuse_symbol("XSP");
    let td = client(&fake);
    let expiry = day(2026, 9, 18);
    let xsp = option("XSP", "XSP", expiry, dec!(775));
    let spxw = option("SPX", "SPXW", expiry, dec!(7750));
    td.spot("SPX").await.unwrap();
    assert!(td.spot("XSP").await.is_err());
    let quotes = td.quotes(&[xsp.clone(), spxw.clone()]).await.unwrap();
    assert_eq!(quotes.len(), 1);
    assert_eq!(quotes[0].contract, spxw);
    assert_eq!(OptionQuoteSource::health(&td), Health::Ready);

    let at = ny(2026, 8, 27, 12, 0);
    assert!(td.spot_at("XSP", at).await.is_err());
    let quotes = td.quotes_at(&[xsp.clone(), spxw], at).await.unwrap();
    assert_eq!(quotes.len(), 1);
    assert_eq!(HistorySource::health(&td), Health::Ready);

    // Asked for alone it is an error, not an empty answer.
    assert!(td.quotes(std::slice::from_ref(&xsp)).await.is_err());
    assert!(td.quotes_at(&[xsp], at).await.is_err());
}

/// The other way round, the SPX half failing still fails the book, whatever
/// XSP answered.
#[tokio::test]
async fn xsp_quotes_do_not_stand_in_for_a_missing_spx_book() {
    let fake = FakeThetaTerminal::start().await;
    fake.refuse_symbol("SPXW");
    let td = client(&fake);
    let expiry = day(2026, 9, 18);
    let xsp = option("XSP", "XSP", expiry, dec!(775));
    let spxw = option("SPX", "SPXW", expiry, dec!(7750));
    assert!(td.quotes(&[xsp.clone(), spxw]).await.is_err());
    // An SPX strike nobody lists: no data for the book, as before XSP was
    // asked about at all.
    let fake = FakeThetaTerminal::start().await;
    let unlisted = option("SPX", "SPXW", expiry, dec!(1));
    let err = client(&fake).quotes(&[xsp, unlisted]).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "thetadata has no data for any of the 2 requested contracts"
    );
}

// --------------------------------------------------------------- history

#[tokio::test]
async fn a_stocks_past_is_the_consolidated_quote_and_the_close_the_report() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake);
    let noon = ny(2026, 8, 27, 12, 0);
    let spot = td.spot_at("ACME", noon).await.unwrap();
    assert_eq!(spot.last, level(&fake, "ACME", noon));
    assert_eq!(spot.as_of, noon);
    let close_26 = level(&fake, "ACME", ny(2026, 8, 26, 16, 0));
    assert_eq!(spot.change, Some(spot.last - close_26));
    assert_eq!(
        queries(&fake, Endpoint::StockAtTimeQuote),
        [
            "symbol=ACME&venue=utp_cta&start_date=20260827&end_date=20260827\
          &time_of_day=12:00:00.000&format=json"
        ]
    );
    // Kept: stepping back costs nothing.
    fake.clear_requests();
    td.spot_at("ACME", noon).await.unwrap();
    assert!(fake.requests().is_empty());

    // The open is read a minute in, as the index is.
    let open = td.spot_at("ACME", ny(2026, 8, 27, 9, 30)).await.unwrap();
    assert_eq!(open.last, level(&fake, "ACME", ny(2026, 8, 27, 9, 31)));
    assert_eq!(open.as_of, ny(2026, 8, 27, 9, 30));

    // At the bell and after it, the close.
    fake.clear_requests();
    let close = level(&fake, "ACME", ny(2026, 8, 27, 16, 0));
    for hour in [16, 18] {
        let spot = td.spot_at("ACME", ny(2026, 8, 27, hour, 0)).await.unwrap();
        assert_eq!(spot.last, close);
    }
    assert!(queries(&fake, Endpoint::StockAtTimeQuote).is_empty());
    let kept = td.close_on("ACME", day(2026, 8, 27)).await.unwrap();
    assert_eq!(kept.map(|c| format!("{c:.2}")), Some(format!("{close:.2}")));

    // No report: the last quote at the bell, never an after-hours one.
    let td = client(&fake);
    fake.fail(Endpoint::StockHistoryEod, Failure::Status(500));
    fake.clear_requests();
    let spot = td.spot_at("ACME", ny(2026, 8, 27, 18, 0)).await.unwrap();
    assert_eq!((spot.last, spot.change), (close, None));
    assert!(queries(&fake, Endpoint::StockAtTimeQuote)[0].contains("time_of_day=16:00:00.000"));
}

#[tokio::test]
async fn a_past_the_plan_does_not_cover_is_a_sentence_and_no_fault() {
    let fake = FakeThetaTerminal::start().await;
    let td = client(&fake);
    let before = td.spot_at("ACME", ny(2020, 6, 1, 12, 0)).await.unwrap_err();
    assert!(before.is_no_history());
    assert!(
        before
            .to_string()
            .ends_with("ACME stock history needs Stocks Value (from 2021-01-01) or better"),
        "{before}"
    );
    fake.set_stocks_tier(StocksTier::Free);
    assert!(td
        .spot_at("ACME", ny(2026, 8, 27, 12, 0))
        .await
        .unwrap_err()
        .is_no_history());
    fake.set_stocks_tier(StocksTier::Value);
    // Saturday.
    let err = td
        .spot_at("ACME", ny(2026, 8, 29, 12, 0))
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("no ACME price at 2026-08-29 12:00 New York time"),
        "{err}"
    );
    assert_eq!(HistorySource::health(&td), Health::Ready);
}

/// A two-leg spread in one expiry comes with a dozen calibration candidates.
/// They are quoted, but their greeks are shown nowhere and are not asked for,
/// so the legs' own still go contract by contract.
#[tokio::test]
async fn calibration_candidates_ask_for_no_history_greeks() {
    let fake = FakeThetaTerminal::start().await;
    let td = ThetaData::with_clock(
        ThetaDataConfig::new(&fake.base_url())
            .unwrap()
            .with_greeks(GreeksMode::ThetaData)
            .with_retries(0, Duration::from_millis(1), Duration::from_millis(1)),
        Arc::new(FixedClock(fake_now())),
    );
    let mut registry = ProviderRegistry::new();
    registry.history(Arc::new(td));
    let at = ny(2026, 8, 27, 12, 0);
    let expiry = day(2026, 10, 16);
    let legs = vec![
        option("ACME", "ACME", expiry, dec!(175)),
        option("ACME", "ACME", expiry, dec!(165)),
    ];
    let snapshot = registry
        .history_chain_at(at)
        .unwrap()
        .snapshot(&SnapshotRequest::new("ACME", legs.clone()))
        .await
        .unwrap();
    assert!(
        snapshot.quotes.len() > GREEKS_SINGLY_MAX,
        "{} quotes, candidates included",
        snapshot.quotes.len()
    );
    let asked = queries(&fake, Endpoint::OptionHistoryGreeksFirstOrder);
    assert_eq!(asked.len(), legs.len(), "{asked:?}");
    assert!(asked.iter().all(|q| q.contains("&strike=")), "{asked:?}");
    for quote in &snapshot.quotes {
        assert_eq!(
            quote.greeks_hint.is_some(),
            legs.contains(&quote.contract),
            "{}",
            quote.contract.to_tos_code()
        );
    }
}
