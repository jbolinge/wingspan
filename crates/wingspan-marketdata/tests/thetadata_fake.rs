//! The real client against the fake Theta Terminal
//! (`wingspan_marketdata::testing::thetadata`): round trips back to the
//! `FixtureSource` every fake price is synthesized from, the subscription
//! tiers and the MDDS status as the terminal reports them, the probe's
//! sentences — and the fake's own fidelity (CSV by default, the error codes,
//! the shutdown path logged as outside the closed set).

use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use approx::assert_relative_eq;
use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use wingspan_core::contract::{OptionContract, Right, Settlement};
use wingspan_core::market::{Health, OptionQuote};
use wingspan_marketdata::source::mark_of;
use wingspan_marketdata::testing::thetadata::{
    fake_now, Failure, FakeTerminalConfig, FakeThetaTerminal, IndicesTier, OptionsTier,
};
use wingspan_marketdata::{
    Endpoint, ExpiryKind, FixedClock, GreeksMode, GreeksTier, HistorySource, MarketDataError,
    MddsStatus, OptionQuoteSource, SpotSource, ThetaData, ThetaDataConfig,
};

fn day(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

fn contract(root: &str, expiry: NaiveDate, strike: Decimal, right: Right) -> OptionContract {
    OptionContract {
        underlying: "SPX".into(),
        root: root.into(),
        expiry,
        settlement: if root == "SPX" {
            Settlement::Am
        } else {
            Settlement::Pm
        },
        strike,
        right,
        multiplier: 100,
    }
}

fn config(fake: &FakeThetaTerminal) -> ThetaDataConfig {
    ThetaDataConfig::new(&fake.base_url())
        .unwrap()
        .with_retries(3, Duration::from_millis(1), Duration::from_millis(4))
}

fn client(fake: &FakeThetaTerminal, mode: GreeksMode) -> ThetaData {
    ThetaData::with_clock(
        config(fake).with_greeks(mode),
        Arc::new(FixedClock(fake_now())),
    )
}

fn book() -> Vec<OptionContract> {
    let sep18 = day(2026, 9, 18);
    vec![
        contract("SPXW", sep18, Decimal::from(7750), Right::Put),
        contract("SPXW", sep18, Decimal::from(7800), Right::Call),
        contract("SPXW", sep18, Decimal::from(7600), Right::Put),
        contract("SPX", sep18, Decimal::from(7500), Right::Put),
        contract("SPXW", day(2026, 10, 30), Decimal::from(7000), Right::Put),
        contract("SPX", day(2027, 2, 19), Decimal::from(7325), Right::Put),
    ]
}

/// What `ThetaData::quotes` must return for `c`, from the fixture quote the
/// fake synthesized it from.
fn expected(fixture_quote: &OptionQuote, now: DateTime<Utc>) -> OptionQuote {
    let (bid, ask) = match (fixture_quote.bid, fixture_quote.ask) {
        (Some(b), Some(a)) if b.is_zero() && a.is_zero() => (None, None),
        other => other,
    };
    OptionQuote {
        contract: fixture_quote.contract.clone(),
        bid,
        ask,
        last: None,
        mark: mark_of(bid, ask, None),
        iv_hint: None,
        greeks_hint: None,
        as_of: now,
        volume: None,
        open_interest: None,
    }
}

#[tokio::test]
async fn quotes_round_trip_to_the_fixture_they_were_synthesized_from() {
    let fake = FakeThetaTerminal::start().await;
    // An off-grid strike the fixture would not list, registered.
    let odd = contract(
        "SPXW",
        day(2026, 9, 18),
        Decimal::from_str("7752.5").unwrap(),
        Right::Call,
    );
    fake.list_contracts(std::slice::from_ref(&odd));
    let theta = client(&fake, GreeksMode::Computed);
    let mut legs = book();
    legs.push(odd);
    let quotes = theta.quotes(&legs).await.unwrap();
    assert_eq!(quotes.len(), legs.len());
    let now = fake_now();
    for leg in &legs {
        let got = quotes.iter().find(|q| &q.contract == leg).unwrap();
        let want = expected(&fake.fixture().quote_at(leg, now), now);
        assert_eq!(got, &want, "{}", leg.to_tos_code());
        assert!(got.mark.is_some(), "{}", leg.to_tos_code());
    }
    // One request per (root, expiry), exactly as specified, and nothing else.
    let mut queries: Vec<String> = fake
        .requests_to(Endpoint::OptionSnapshotQuote)
        .into_iter()
        .map(|r| r.raw_query)
        .collect();
    queries.sort();
    assert_eq!(
        queries,
        vec![
            "symbol=SPX&expiration=20260918&format=json",
            "symbol=SPX&expiration=20270219&format=json",
            "symbol=SPXW&expiration=20260918&format=json",
            "symbol=SPXW&expiration=20261030&format=json",
        ]
    );
    assert_eq!(fake.requests().len(), 4, "computed mode asks no greeks");
    assert!(fake.requests().iter().all(|r| r.endpoint.is_some()));
}

#[tokio::test]
async fn greeks_round_trip_through_the_unit_conversion() {
    for (tier, gamma) in [(OptionsTier::Standard, false), (OptionsTier::Pro, true)] {
        let fake = FakeThetaTerminal::start_with(FakeTerminalConfig {
            options_tier: tier,
            ..FakeTerminalConfig::default()
        })
        .await;
        let theta = client(&fake, GreeksMode::ThetaData);
        let quotes = theta.quotes(&book()).await.unwrap();
        let now = fake_now();
        for leg in book() {
            let got = quotes.iter().find(|q| q.contract == leg).unwrap();
            let fixture = fake.fixture().quote_at(&leg, now);
            let h = fixture.greeks_hint.unwrap();
            let hint = got
                .greeks_hint
                .unwrap_or_else(|| panic!("{tier:?} {}", leg.to_tos_code()));
            assert_relative_eq!(hint.delta.unwrap(), h.delta.unwrap(), max_relative = 1e-12);
            // Theta per calendar day (the fixture's is per year); vega per
            // vol point (the wire's is per 1.00 of vol).
            assert_relative_eq!(
                hint.theta.unwrap(),
                h.theta.unwrap() / 365.0,
                max_relative = 1e-12
            );
            assert_relative_eq!(
                hint.vega.unwrap(),
                h.vega.unwrap() / 100.0,
                max_relative = 1e-12
            );
            if gamma {
                assert_relative_eq!(hint.gamma.unwrap(), h.gamma.unwrap(), max_relative = 1e-12);
            } else {
                assert_eq!(hint.gamma, None, "Options Standard has no gamma");
            }
            assert_eq!(got.iv_hint, None);
            // The prices are the same as in computed mode.
            assert_eq!(got.bid, expected(&fixture, now).bid);
        }
        let tier_seen = theta.status().greeks_tier;
        assert_eq!(
            tier_seen,
            Some(if gamma {
                GreeksTier::All
            } else {
                GreeksTier::FirstOrder
            })
        );
        // Four (root, expiry) groups: Pro asks /all for each; Standard
        // wastes one 471 between them and asks first_order for each.
        let (all, first_order) = if gamma { (4, 0) } else { (1, 4) };
        assert_eq!(
            fake.requests_to(Endpoint::OptionSnapshotGreeksAll).len(),
            all,
            "{tier:?}"
        );
        assert_eq!(
            fake.requests_to(Endpoint::OptionSnapshotGreeksFirstOrder)
                .len(),
            first_order,
            "{tier:?}"
        );
    }
}

#[tokio::test]
async fn options_value_has_no_greeks_but_still_quotes() {
    let fake = FakeThetaTerminal::start_with(FakeTerminalConfig {
        options_tier: OptionsTier::Value,
        ..FakeTerminalConfig::default()
    })
    .await;
    let theta = client(&fake, GreeksMode::ThetaData);
    let quotes = theta.quotes(&book()).await.unwrap();
    assert_eq!(quotes.len(), book().len());
    assert!(quotes.iter().all(|q| q.greeks_hint.is_none()));
    assert_eq!(theta.status().greeks_tier, Some(GreeksTier::Unavailable));
    assert!(
        matches!(OptionQuoteSource::health(&theta), Health::Degraded(r) if r.starts_with("greeks are computed by Wingspan: "))
    );
}

#[tokio::test]
async fn spot_round_trips_with_the_change_from_the_prior_close() {
    let fake = FakeThetaTerminal::start().await;
    let theta = client(&fake, GreeksMode::Computed);
    let spot = theta.spot("SPX").await.unwrap();
    let now = fake_now();
    assert_eq!(spot.as_of, now);
    let level = fake.fixture().history_spot(now);
    assert_eq!(
        spot.last,
        Decimal::from_str(&format!("{level:.2}")).unwrap()
    );
    let friday = day(2026, 8, 28);
    let close = fake
        .fixture()
        .close_on("SPX", friday)
        .await
        .unwrap()
        .unwrap();
    let close = Decimal::from_str(&format!("{close:.2}")).unwrap();
    assert_eq!(spot.change, Some(spot.last - close));
    let eod = fake.requests_to(Endpoint::IndexHistoryEod);
    assert_eq!(eod.len(), 1);
    assert_eq!(
        eod[0].raw_query,
        "symbol=SPX&start_date=20260828&end_date=20260828&format=json"
    );
}

#[tokio::test]
async fn the_chain_round_trips_with_volume_and_open_interest() {
    let fake = FakeThetaTerminal::start().await;
    let theta = client(&fake, GreeksMode::Computed);
    let listed = theta.expirations("SPX").await.unwrap();
    let today = day(2026, 8, 31);
    let fixture_listing = fake.fixture().listed_expirations(today);
    let key = |e: &wingspan_marketdata::ChainExpiry| (e.expiry, e.root.clone(), e.settlement);
    assert_eq!(
        listed.iter().map(key).collect::<Vec<_>>(),
        fixture_listing.iter().map(key).collect::<Vec<_>>(),
        "the past the terminal also lists is filtered out"
    );
    for (got, want) in listed.iter().zip(&fixture_listing) {
        if want.kind != ExpiryKind::Quarterly {
            assert_eq!(got.kind, want.kind, "{} {}", got.root, got.expiry);
        }
    }
    let expiry = listed
        .iter()
        .find(|e| e.root == "SPXW" && e.expiry == day(2026, 9, 18))
        .unwrap();
    let chain = theta.chain("SPX", expiry, None).await.unwrap();
    let strikes = wingspan_marketdata::FixtureSource::chain_strikes_around(7750.0, 18);
    assert_eq!(chain.len(), strikes.len() * 2);
    let now = fake_now();
    for quote in &chain {
        let fixture = fake.fixture().quote_at(&quote.contract, now);
        let want = expected(&fixture, now);
        assert_eq!(
            (quote.bid, quote.ask, quote.mark),
            (want.bid, want.ask, want.mark)
        );
        let k = i64::try_from(quote.contract.strike.trunc().mantissa()).unwrap()
            / 10_i64.pow(quote.contract.strike.trunc().scale());
        let volume = ((k / 5) % 11) * 17;
        assert_eq!(quote.volume, Some(u64::try_from(volume).unwrap()));
        assert_eq!(
            quote.last,
            if volume > 0 { fixture.mark } else { None },
            "{}",
            quote.contract.to_tos_code()
        );
        assert_eq!(
            quote.open_interest,
            Some(u64::try_from(((k / 5) % 13) * 101).unwrap())
        );
    }
}

#[tokio::test]
async fn subscription_tiers_and_mdds_reach_the_user_as_sentences() {
    let fake = FakeThetaTerminal::start_with(FakeTerminalConfig {
        indices_tier: IndicesTier::None,
        ..FakeTerminalConfig::default()
    })
    .await;
    let theta = client(&fake, GreeksMode::Computed);
    let err = theta.spot("SPX").await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "thetadata returned HTTP 403: your Theta Data subscription does not include real-time index data (Indices Standard or Pro)"
    );
    // The options are fine.
    assert_eq!(theta.quotes(&book()).await.unwrap().len(), book().len());

    fake.set_indices_tier(IndicesTier::Standard);
    theta.spot("SPX").await.unwrap();
    assert_eq!(SpotSource::health(&theta), Health::Ready);

    fake.set_mdds(MddsStatus::Disconnected);
    let err = theta.quotes(&book()).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "thetadata returned HTTP 474: Theta Terminal has lost its connection to Theta Data"
    );
}

#[tokio::test]
async fn the_probe_names_the_terminal_and_the_subscriptions() {
    let fake = FakeThetaTerminal::start().await;
    let theta = client(&fake, GreeksMode::ThetaData);
    let before = theta.status();
    let probe = theta.probe(true).await;
    assert_eq!(probe.base_url, fake.base_url());
    assert!(probe.reachable);
    assert_eq!(probe.mdds, Some(MddsStatus::Connected));
    assert_eq!(probe.terminal, "reachable; MDDS CONNECTED to Theta Data");
    let index = probe.index.unwrap();
    assert!(index.ok);
    assert_eq!(
        index.detail,
        "real-time SPX index data: SPX 7750 at 12:00:00 New York time"
    );
    let greeks = probe.greeks.unwrap();
    assert!(greeks.ok);
    assert_eq!(
        greeks.detail,
        "Options Standard: delta, theta and vega from Theta Data (gamma is computed by Wingspan)"
    );
    // A single near-ATM contract on the first SPXW expiry after today
    // (today's 0DTE leaves the snapshots once its session ends).
    let asked: Vec<String> = fake
        .requests_to(Endpoint::OptionSnapshotGreeksFirstOrder)
        .into_iter()
        .map(|r| r.raw_query)
        .collect();
    assert_eq!(
        asked,
        vec!["symbol=SPXW&expiration=20260901&strike=7750.000&right=call&format=json"]
    );
    assert_eq!(fake.requests_to(Endpoint::MddsStatus)[0].raw_query, "");
    // The probe changes nothing the refresh relies on.
    assert_eq!(theta.status(), before);
    assert_eq!(theta.status().greeks_tier, None);

    fake.set_options_tier(OptionsTier::Pro);
    let greeks = theta.probe(true).await.greeks.unwrap();
    assert_eq!(
        (greeks.ok, greeks.detail.as_str()),
        (
            true,
            "Options Pro: delta, gamma, theta and vega from Theta Data"
        )
    );
    fake.set_options_tier(OptionsTier::Value);
    let greeks = theta.probe(true).await.greeks.unwrap();
    assert_eq!(
        (greeks.ok, greeks.detail.as_str()),
        (
            false,
            "your Theta Data subscription does not include option greeks — every greek is computed by Wingspan"
        )
    );

    fake.set_indices_tier(IndicesTier::None);
    let probe = theta.probe(true).await;
    let index = probe.index.unwrap();
    assert!(!index.ok);
    assert_eq!(
        index.detail,
        "your Theta Data subscription does not include real-time index data (Indices Standard or Pro) — spot comes from the next rung"
    );
    assert_eq!(
        probe.greeks.unwrap().detail,
        "not checked: no SPX level to pick a strike"
    );

    // Without `subscriptions`, only the status endpoint is asked.
    fake.clear_requests();
    let probe = theta.probe(false).await;
    assert!(probe.index.is_none() && probe.greeks.is_none());
    assert_eq!(fake.requests().len(), 1);
}

/// Only a non-empty answer proves an endpoint is in the subscription. A 472
/// (or an empty answer) on `/greeks/all` — a contract with no data, as an
/// expired 0DTE is after its session — must not read as Options Pro.
#[tokio::test]
async fn the_probe_does_not_take_no_data_for_a_greeks_tier() {
    let fake = FakeThetaTerminal::start().await;
    let theta = client(&fake, GreeksMode::ThetaData);
    for failure in [Failure::Status(472), Failure::EmptyResponse] {
        fake.clear_failures();
        fake.fail(Endpoint::OptionSnapshotGreeksAll, failure);
        let greeks = theta.probe(true).await.greeks.unwrap();
        assert!(greeks.ok, "first_order answered: {}", greeks.detail);
        assert!(!greeks.detail.contains("Options Pro"), "{}", greeks.detail);
        assert_eq!(
            greeks.detail,
            "Options Standard or better: delta, theta and vega from Theta Data (whether gamma \
             is too could not be told: /greeks/all had no data for SPXW 2026-09-01 7750 call)"
        );
    }
    // No data on both: nothing was proved either way.
    fake.fail(
        Endpoint::OptionSnapshotGreeksFirstOrder,
        Failure::Status(472),
    );
    let greeks = theta.probe(true).await.greeks.unwrap();
    assert!(!greeks.ok);
    assert!(
        greeks
            .detail
            .starts_with("not checked: Theta Data had no greeks for SPXW 2026-09-01"),
        "{}",
        greeks.detail
    );

    // A failure on first_order names first_order's path, not /all's.
    fake.clear_failures();
    fake.fail(
        Endpoint::OptionSnapshotGreeksFirstOrder,
        Failure::Status(404),
    );
    let greeks = theta.probe(true).await.greeks.unwrap();
    assert!(!greeks.ok);
    assert_eq!(
        greeks.detail,
        "the Theta Terminal does not know /option/snapshot/greeks/first_order — update the \
         Theta Terminal"
    );
}

/// Indices Value has the at-time/history price but no price snapshot (the
/// vendor's access table; `/index/snapshot/price` is `x-min-subscription:
/// standard`): live spot is refused and comes from the next rung, while time
/// travel still has SPX.
#[tokio::test]
async fn indices_value_has_no_live_spot_but_has_history() {
    let fake = FakeThetaTerminal::start_with(FakeTerminalConfig {
        indices_tier: IndicesTier::Value,
        ..FakeTerminalConfig::default()
    })
    .await;
    let theta = client(&fake, GreeksMode::Computed);
    let err = theta.spot("SPX").await.unwrap_err();
    assert!(
        matches!(err, MarketDataError::Http { status: 403, .. }),
        "{err}"
    );
    let index = theta.probe(true).await.index.unwrap();
    assert!(!index.ok);
    assert_eq!(
        index.detail,
        "your Theta Data subscription does not include real-time index data (Indices \
         Standard or Pro) — spot comes from the next rung"
    );
    let at = fake_now() - chrono::Duration::days(3) - chrono::Duration::hours(1);
    let past = theta.spot_at("SPX", at).await.unwrap();
    assert_eq!(past.as_of, at);
    assert!(past.last > Decimal::ZERO);
}

/// Outside the session a snapshot is the last session's last message,
/// stamped then, and contracts whose expiry session has ended are gone —
/// as the vendor documents, and as a real terminal answers on a weekend.
#[tokio::test]
async fn after_the_close_and_at_the_weekend_snapshots_are_the_last_sessions() {
    use wingspan_marketdata::testing::thetadata::FakeTerminalConfig as Cfg;
    // Friday 2026-09-04, 17:00 New York; then Saturday noon.
    let friday_evening = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 9, 4, 21, 0, 0).unwrap();
    let saturday = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 9, 5, 16, 0, 0).unwrap();
    let friday_close = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 9, 4, 20, 0, 0).unwrap();
    let friday = day(2026, 9, 4);
    for now in [friday_evening, saturday] {
        let clock: Arc<dyn wingspan_marketdata::Clock> = Arc::new(FixedClock(now));
        let fake = FakeThetaTerminal::start_with(Cfg {
            clock: clock.clone(),
            ..Cfg::default()
        })
        .await;
        let theta = ThetaData::with_clock(config(&fake), clock);
        let spot = theta.spot("SPX").await.unwrap();
        assert_eq!(spot.as_of, friday_close, "{now}");
        let level: Decimal = format!("{:.2}", fake.fixture().history_spot(friday_close))
            .parse()
            .unwrap();
        assert_eq!(spot.last, level);

        // Friday's own SPXW (expired at Friday's close) is gone; a later one
        // is quoted as of Friday's close.
        let later = contract("SPXW", day(2026, 9, 18), Decimal::from(7750), Right::Put);
        let gone = contract("SPXW", friday, Decimal::from(7750), Right::Put);
        fake.list_contracts(&[later.clone(), gone.clone()]);
        let quotes = theta.quotes(&[later.clone(), gone]).await.unwrap();
        assert_eq!(quotes.len(), 1, "{now}");
        assert_eq!(quotes[0].contract, later);
        assert_eq!(quotes[0].as_of, friday_close);
    }
}

/// A 0DTE after its session, and an AM monthly on its own expiry day, have
/// no snapshot.
#[tokio::test]
async fn expired_today_and_am_on_its_day_have_no_snapshot() {
    use wingspan_marketdata::testing::thetadata::FakeTerminalConfig as Cfg;
    // Friday 2026-09-18 (a third Friday), 11:00 and then 16:30 New York.
    let morning = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 9, 18, 15, 0, 0).unwrap();
    let evening = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 9, 18, 20, 30, 0).unwrap();
    let sep18 = day(2026, 9, 18);
    let pm = contract("SPXW", sep18, Decimal::from(7750), Right::Put);
    let am = contract("SPX", sep18, Decimal::from(7750), Right::Put);
    for (now, pm_quoted) in [(morning, true), (evening, false)] {
        let clock: Arc<dyn wingspan_marketdata::Clock> = Arc::new(FixedClock(now));
        let fake = FakeThetaTerminal::start_with(Cfg {
            clock,
            ..Cfg::default()
        })
        .await;
        fake.list_contracts(&[pm.clone(), am.clone()]);
        let snapshot = |root: &str| {
            let url = format!(
                "{}/option/snapshot/quote?symbol={root}&expiration=20260918&format=json",
                fake.base_url()
            );
            async move { reqwest::get(url).await.unwrap().status().as_u16() }
        };
        assert_eq!(snapshot("SPX").await, 472, "AM on its own day, {now}");
        assert_eq!(
            snapshot("SPXW").await,
            if pm_quoted { 200 } else { 472 },
            "{now}"
        );
    }
}

#[tokio::test]
async fn the_probe_words_each_mdds_status_and_a_v2_terminal() {
    let fake = FakeThetaTerminal::start().await;
    let theta = client(&fake, GreeksMode::Computed);
    for (status, sentence) in [
        (MddsStatus::Unverified, "reachable, but MDDS is UNVERIFIED — restart the Theta Terminal (its login was not accepted, or another terminal took the session over)"),
        (MddsStatus::Disconnected, "reachable, but MDDS is DISCONNECTED — the terminal has lost its connection to Theta Data"),
        (MddsStatus::Error, "reachable, but MDDS reports ERROR — restart the Theta Terminal"),
        (MddsStatus::Other("WARMING UP".into()), "reachable, but MDDS says WARMING UP"),
    ] {
        fake.set_mdds(status.clone());
        let probe = theta.probe(true).await;
        assert_eq!(probe.mdds, Some(status));
        assert_eq!(probe.terminal, sentence);
        // Every data endpoint answers 474 meanwhile.
        assert_eq!(
            probe.index.unwrap().detail,
            "Theta Terminal has lost its connection to Theta Data"
        );
    }
    fake.set_mdds(MddsStatus::Connected);
    fake.fail(Endpoint::MddsStatus, Failure::Status(410));
    let probe = theta.probe(false).await;
    assert!(probe.reachable);
    assert_eq!(probe.mdds, None);
    assert_eq!(
        probe.terminal,
        "that is a v2 Theta Terminal; Wingspan needs v3"
    );
}

#[tokio::test]
async fn the_probe_of_a_terminal_that_is_not_running() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let theta = ThetaData::new(ThetaDataConfig::new(&format!("http://127.0.0.1:{port}")).unwrap());
    let probe = theta.probe(true).await;
    assert!(!probe.reachable);
    assert_eq!(probe.mdds, None);
    assert_eq!(
        probe.terminal,
        format!(
            "thetadata is unreachable: Theta Terminal is not running at http://127.0.0.1:{port}/v3"
        )
    );
    assert!(probe.index.is_none() && probe.greeks.is_none());
}

#[tokio::test]
async fn the_fake_holds_the_concurrency_cap_up() {
    let fake = FakeThetaTerminal::start_with(FakeTerminalConfig {
        latency: Duration::from_millis(200),
        ..FakeTerminalConfig::default()
    })
    .await;
    let theta = ThetaData::with_clock(
        config(&fake).with_max_in_flight(2),
        Arc::new(FixedClock(fake_now())),
    );
    let legs: Vec<OptionContract> = (0..5)
        .map(|i| {
            contract(
                "SPXW",
                day(2026, 9, 4) + chrono::Duration::days(7 * i),
                Decimal::from(7750),
                Right::Put,
            )
        })
        .collect();
    assert_eq!(theta.quotes(&legs).await.unwrap().len(), 5);
    assert_eq!(fake.requests().len(), 5);
    assert_eq!(fake.max_in_flight(), 2);
}

#[tokio::test]
async fn injected_failures_reach_the_client_as_the_terminal_would_send_them() {
    let fake = FakeThetaTerminal::start().await;
    let theta = client(&fake, GreeksMode::Computed);
    fake.fail_times(Endpoint::OptionSnapshotQuote, Failure::Status(429), 2);
    assert_eq!(theta.quotes(&book()[..1]).await.unwrap().len(), 1);
    assert_eq!(fake.requests_to(Endpoint::OptionSnapshotQuote).len(), 3);

    fake.fail(
        Endpoint::OptionSnapshotQuote,
        Failure::Body {
            status: 200,
            content_type: "text/csv".into(),
            body: "timestamp,bid,ask\r\n".into(),
        },
    );
    let err = theta.quotes(&book()[..1]).await.unwrap_err();
    assert!(matches!(err, MarketDataError::Decode { .. }), "{err}");

    fake.fail(Endpoint::OptionSnapshotQuote, Failure::EmptyResponse);
    let err = theta.quotes(&book()[..1]).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "thetadata has no data for any of the 1 requested contracts"
    );

    fake.fail(
        Endpoint::OptionSnapshotQuote,
        Failure::StatusBody(470, "bad day".into()),
    );
    let err = theta.quotes(&book()[..1]).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "thetadata returned HTTP 470: the Theta Terminal reported a general error: bad day"
    );

    fake.clear_failures();
    fake.fail(
        Endpoint::IndexSnapshotPrice,
        Failure::Delay(Duration::from_millis(500)),
    );
    let slow = ThetaData::with_clock(
        config(&fake).with_timeouts(Duration::from_millis(100), Duration::from_secs(1)),
        Arc::new(FixedClock(fake_now())),
    );
    assert!(matches!(
        slow.spot("SPX").await.unwrap_err(),
        MarketDataError::Timeout { .. }
    ));
    fake.clear_failures();
    assert_eq!(theta.quotes(&book()[..1]).await.unwrap().len(), 1);
}

#[tokio::test]
async fn the_fake_speaks_csv_by_default_and_logs_paths_outside_the_closed_set() {
    let fake = FakeThetaTerminal::start().await;
    let http = reqwest::Client::new();
    let get = |path: &str| {
        let url = format!("{}{path}", fake.uri());
        let http = http.clone();
        async move {
            let response = http.get(url).send().await.unwrap();
            let status = response.status().as_u16();
            let content_type = response
                .headers()
                .get("content-type")
                .map(|v| v.to_str().unwrap().to_string())
                .unwrap_or_default();
            (status, content_type, response.text().await.unwrap())
        }
    };
    let (status, content_type, body) =
        get("/v3/option/snapshot/quote?symbol=SPXW&expiration=20260918&strike=7750&right=put")
            .await;
    assert_eq!((status, content_type.as_str()), (200, "text/csv"));
    assert!(
        body.starts_with("symbol,expiration,strike,right,"),
        "{body}"
    );
    assert!(body.contains("SPXW,2026-09-18,7750.000,PUT,"), "{body}");
    assert_eq!(body.lines().count(), 2, "header and one contract: {body}");

    let (status, content_type, body) = get(
        "/v3/option/snapshot/quote?symbol=SPXW&expiration=20260918&strike=7750.000&right=put&format=json",
    )
    .await;
    assert_eq!((status, content_type.as_str()), (200, "application/json"));
    assert!(body.contains("\"ext\":0"), "an unknown key per row: {body}");
    assert!(body.contains("\"strike\":7750.000"), "{body}");
    assert!(body.contains("T12:00:00.000\""), "{body}");

    assert_eq!(get("/v2/hist/option/quote").await.0, 410);
    assert_eq!(get("/v3/option/snapshot/everything").await.0, 404);
    assert_eq!(
        get("/v3/option/snapshot/quote?symbol=SPXW&expiration=Sept&format=json")
            .await
            .0,
        473
    );
    assert_eq!(
        get("/v3/option/snapshot/quote?symbol=ZZZZ&expiration=20260918&format=json")
            .await
            .0,
        472
    );
    assert_eq!(
        get("/v3/option/snapshot/quote?symbol=SPXW&expiration=20260828&format=json")
            .await
            .0,
        472,
        "expired"
    );
    let (status, _, body) = get("/v3/terminal/mdds/status").await;
    assert_eq!((status, body.as_str()), (200, "CONNECTED"));
    let (status, _, body) = get("/v3/terminal/shutdown").await;
    assert_eq!((status, body.as_str()), (200, "SHUTTING DOWN"));
    let shutdown = fake
        .requests()
        .into_iter()
        .find(|r| r.path == "/v3/terminal/shutdown")
        .unwrap();
    assert_eq!(shutdown.endpoint, None, "logged as outside the closed set");
}

#[tokio::test]
async fn a_whole_session_of_the_client_never_leaves_the_closed_set() {
    let fake = FakeThetaTerminal::start_with(FakeTerminalConfig {
        options_tier: OptionsTier::Standard,
        ..FakeTerminalConfig::default()
    })
    .await;
    let theta = client(&fake, GreeksMode::ThetaData);
    theta.spot("SPX").await.unwrap();
    theta.quotes(&book()).await.unwrap();
    let listed = theta.expirations("SPX").await.unwrap();
    theta.chain("SPX", &listed[0], None).await.unwrap();
    for symbol in ["XSP", "ACME"] {
        theta.spot(symbol).await.unwrap();
        let listed = theta.expirations(symbol).await.unwrap();
        theta.chain(symbol, &listed[1], None).await.unwrap();
    }
    let _ = theta.probe(true).await;
    let _ = theta.self_check().await;
    let log = fake.requests();
    assert!(log.len() >= 10);
    for request in log {
        assert!(request.endpoint.is_some(), "{}", request.path);
        assert!(!request.path.contains("shutdown"));
        assert!(request.path.starts_with("/v3/"));
        if request.endpoint != Some(Endpoint::MddsStatus) {
            assert!(
                request.raw_query.ends_with("format=json"),
                "{}",
                request.raw_query
            );
        }
    }
}
