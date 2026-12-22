//! Theta Data, end to end at the service level (since 0.8.0): the real
//! `providers::build` + `AppState` against the fake Theta Terminal
//! (`wingspan_marketdata::testing::thetadata`) — never a real terminal, never
//! the network.
//!
//! The fake runs on the demo's fixed clock (Monday 2026-08-31 12:00 New
//! York) and synthesizes every price from the same deterministic
//! `FixtureSource` surface the demo uses, so expectations are computed from
//! `fake.fixture()`. The book is `fixtures/trades/legs.csv`; Schwab is
//! unconfigured (no token path), tastytrade and yfinance are off, so the only
//! rungs that can answer are Theta Data and the cache.
//!
//! What is pinned here:
//!
//! * the snapshot says `thetadata` for spot and options, and the book's
//!   quotes are the fake's;
//! * a terminal that is not running falls through to the next rung with the
//!   "Theta Terminal is not running at …" sentence; no Indices subscription
//!   moves only the spot;
//! * the displayed greeks in both modes — Theta Data's delta, theta and vega,
//!   computed gamma on Options Standard, Theta Data's gamma on Pro, the
//!   per-greek `greeks_source` on legs, trades, the portfolio and the chain,
//!   XSP scaling, weighted vega — and that `computed` mode asks for no greeks
//!   at all;
//! * the risk graph is byte-identical between the two modes;
//! * the chain carries volume and open interest;
//! * time travel there and back through Theta Data's history;
//! * the Settings patch, the ladder-missing note, Diagnostics and the
//!   `greeks_mode` echo.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use chrono_tz::America::New_York;
use serde_json::{json, Value};
use wingspan_app::config::{Config, ConfigSources, Layers, Loaded};
use wingspan_app::diagnostics::{diagnostics, Check, Grade};
use wingspan_app::error::ApiError;
use wingspan_app::source::SourceRef;
use wingspan_app::state::{AppOptions, AppState, SavedSourcePolicy};
use wingspan_app::{demo, dto, providers, service, settings};
use wingspan_core::contract::OptionContract;
use wingspan_core::market::OptionQuote;
use wingspan_marketdata::testing::thetadata::{
    FakeTerminalConfig, FakeThetaTerminal, IndicesTier, OptionsTier,
};
use wingspan_marketdata::thetadata::Endpoint;
use wingspan_marketdata::{provider, GreeksMode, MddsStatus};

// ------------------------------------------------------------------ helpers

fn wire<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("every response DTO serialises")
}

fn ny(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
    New_York
        .with_ymd_and_hms(y, m, d, h, min, 0)
        .single()
        .expect("a New York instant")
        .with_timezone(&Utc)
}

fn day(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

fn rfc(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn now() -> DateTime<Utc> {
    demo::clock().now()
}

/// The open contracts of the fixture book — read off the demo wiring, which
/// reaches nothing, so the fake can list them (they are far from the money
/// and outside its synthetic strike grid otherwise).
async fn book_contracts(csv: &Path) -> Vec<OptionContract> {
    let mut options = demo::demo_options();
    options.source_override = Some(SourceRef::Csv {
        path: csv.to_path_buf(),
    });
    let state = AppState::build(demo::demo_config(demo::scratch_dir()), options)
        .await
        .expect("the demo book");
    state.book().contracts.clone()
}

fn fixtures_csv() -> PathBuf {
    demo::fixtures_root().join("legs.csv")
}

async fn fake_with(config: FakeTerminalConfig, csv: &Path) -> FakeThetaTerminal {
    let fake = FakeThetaTerminal::start_with(config).await;
    fake.list_contracts(&book_contracts(csv).await);
    fake
}

async fn fake() -> FakeThetaTerminal {
    fake_with(FakeTerminalConfig::default(), &fixtures_csv()).await
}

/// A non-demo config whose only live rung is Theta Data at `base_url`.
fn config_for(base_url: &str, mode: GreeksMode, state_dir: PathBuf) -> Config {
    let mut config = demo::demo_config(state_dir);
    config.thetadata.enabled = true;
    config.thetadata.base_url = base_url.to_string();
    config.thetadata.greeks = mode;
    config.yfinance.enabled = false;
    assert!(config.schwab.token_path.is_none());
    assert!(!config.tastytrade.enabled);
    config
}

fn options_for(csv: &Path) -> AppOptions {
    AppOptions {
        demo: false,
        valuation_date: Some(demo::valuation_date()),
        clock: demo::clock(),
        source_override: Some(SourceRef::Csv {
            path: csv.to_path_buf(),
        }),
        saved_source: SavedSourcePolicy::Ignore,
        ..AppOptions::default()
    }
}

async fn app_with(config: Config, csv: &Path) -> Arc<AppState> {
    AppState::build(config, options_for(csv))
        .await
        .expect("the app builds")
}

async fn app(fake: &FakeThetaTerminal, mode: GreeksMode) -> Arc<AppState> {
    app_with(
        config_for(&fake.base_url(), mode, demo::scratch_dir()),
        &fixtures_csv(),
    )
    .await
}

/// What the fake synthesized for `contract` at the live instant.
fn fake_quote(fake: &FakeThetaTerminal, contract: &OptionContract) -> OptionQuote {
    let fixture = fake.fixture();
    fixture.quote_at_spot(contract, fixture.history_spot(now()), now())
}

fn contract_of(leg: &Value) -> OptionContract {
    let c = &leg["contract"];
    let code = c["osi"].as_str().unwrap();
    let multiplier = u32::try_from(c["multiplier"].as_u64().unwrap()).unwrap();
    let parsed =
        OptionContract::from_osi_any(code, multiplier).unwrap_or_else(|e| panic!("{code}: {e}"));
    assert_eq!(parsed.to_tos_code(), c["tos_code"].as_str().unwrap());
    parsed
}

fn open_trades(state: &AppState) -> Value {
    wire(&service::trades(state).expect("the open book"))
}

fn all_legs(trades: &Value) -> Vec<Value> {
    trades["trades"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|t| t["legs"].as_array().unwrap().clone())
        .collect()
}

fn source(delta: &str, gamma: &str, theta: &str, vega: &str) -> Value {
    json!({ "delta": delta, "gamma": gamma, "theta": theta, "vega": vega })
}

fn all_computed() -> Value {
    source("computed", "computed", "computed", "computed")
}

fn standard() -> Value {
    source("thetadata", "computed", "thetadata", "thetadata")
}

fn pro() -> Value {
    source("thetadata", "thetadata", "thetadata", "thetadata")
}

/// Equal to within a model's numerical noise (finite-difference greeks of
/// an XSP contract vs its proxy's agree to ~1e-8, not to the bit).
fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-6 * a.abs().max(b.abs()).max(1e-12)
}

/// The same number after a trip through the fake's JSON: `serde_json`
/// without `float_roundtrip` may parse the last bit differently, so "the
/// same" is to a few ulps — nothing a unit mistake (× 100, × 365) could hide
/// in.
fn same(got: Option<f64>, want: Option<f64>) -> bool {
    match (got, want) {
        (Some(a), Some(b)) => (a - b).abs() <= 1e-12 * a.abs().max(b.abs()).max(1e-300),
        (a, b) => a == b,
    }
}

async fn go(state: &AppState, request: Value) -> Result<Value, ApiError> {
    let request: dto::TimeTravelRequest =
        serde_json::from_value(request).expect("a time-travel request");
    service::set_time_travel(state, request)
        .await
        .map(|t| wire(&t))
}

async fn go_to(state: &AppState, at: DateTime<Utc>) -> Value {
    go(state, json!({ "at": rfc(at) }))
        .await
        .unwrap_or_else(|err| panic!("travel to {at}: {} {}", err.slug, err.detail))
}

fn greeks_requests(fake: &FakeThetaTerminal) -> usize {
    [
        Endpoint::OptionSnapshotGreeksAll,
        Endpoint::OptionSnapshotGreeksFirstOrder,
        Endpoint::OptionHistoryGreeksAll,
        Endpoint::OptionHistoryGreeksFirstOrder,
    ]
    .into_iter()
    .map(|e| fake.requests_to(e).len())
    .sum()
}

// ------------------------------------------------------------ the snapshot

/// The default hierarchy's first rung answers both ladders, and the book is
/// priced off exactly the quotes the fake synthesized.
#[tokio::test]
async fn the_snapshot_says_thetadata_for_spot_and_options() {
    let fake = fake().await;
    let state = app(&fake, GreeksMode::Computed).await;

    let snapshot = wire(&service::market_snapshot(&state).unwrap());
    assert_eq!(snapshot["spot_source"], "thetadata", "{snapshot}");
    assert_eq!(snapshot["option_source"], "thetadata", "{snapshot}");
    assert_eq!(snapshot["historical"], false);
    assert_eq!(snapshot["greeks_mode"], "computed");
    assert!(
        snapshot["degraded"].as_array().unwrap().is_empty(),
        "{snapshot}"
    );
    let spot = (fake.fixture().history_spot(now()) * 100.0).round() / 100.0;
    assert!(
        (snapshot["spot"]["last"].as_f64().unwrap() - spot).abs() < 1e-9,
        "{snapshot} vs {spot}"
    );

    let trades = open_trades(&state);
    let legs = all_legs(&trades);
    assert!(!legs.is_empty());
    for leg in &legs {
        let contract = contract_of(leg);
        let q = fake_quote(&fake, &contract);
        let bid = q.bid.map(|b| b.to_string().parse::<f64>().unwrap());
        let ask = q.ask.map(|a| a.to_string().parse::<f64>().unwrap());
        assert_eq!(leg["bid"].as_f64(), bid, "{leg}");
        assert_eq!(leg["ask"].as_f64(), ask, "{leg}");
        assert_eq!(leg["quote_source"], "thetadata", "{leg}");
        assert_eq!(leg["quote_as_of"], rfc(now()), "{leg}");
        assert_eq!(leg["greeks_source"], all_computed(), "{leg}");
    }
    // Computed mode never asks for a greek.
    assert_eq!(greeks_requests(&fake), 0);
    // Every request the app made is one of the closed set.
    for request in fake.requests() {
        assert!(request.endpoint.is_some(), "{request:?}");
        assert!(!request.path.contains("shutdown"), "{request:?}");
    }
}

/// Theta Data is also the history source: the date/time bar enables itself
/// and names it, with no first date (the subscription decides).
#[tokio::test]
async fn theta_data_is_the_history_provider_of_a_real_configuration() {
    let fake = fake().await;
    let state = app(&fake, GreeksMode::Computed).await;
    assert!(state.thetadata.is_some());
    assert_eq!(state.history_names(), [provider::THETADATA]);
    let time = wire(&service::time_travel(&state));
    assert_eq!(time["available"], true, "{time}");
    assert_eq!(time["provider"], "thetadata");
    assert_eq!(time["reason"], Value::Null);
    assert_eq!(time["earliest"], Value::Null);
    assert_eq!(time["live"], true);

    // Disabled: no rung that answers, no history source, the bar disabled.
    let mut config = config_for(&fake.base_url(), GreeksMode::ThetaData, demo::scratch_dir());
    config.thetadata.enabled = false;
    let off = app_with(config, &fixtures_csv()).await;
    assert!(off.thetadata.is_none());
    assert!(off.history_names().is_empty());
    assert_eq!(wire(&service::time_travel(&off))["available"], false);
    // A disabled provider's greeks setting is not in force.
    assert_eq!(off.greeks_mode(), GreeksMode::Computed);
}

/// The terminal is not running: the rung fails at once with the sentence the
/// user can act on, and the cache (seeded by an earlier run against the
/// terminal) answers instead.
#[tokio::test]
async fn a_terminal_that_is_not_running_falls_to_the_next_rung_with_the_sentence() {
    let state_dir = demo::scratch_dir();
    {
        let fake = fake().await;
        let seeded = app_with(
            config_for(&fake.base_url(), GreeksMode::Computed, state_dir.clone()),
            &fixtures_csv(),
        )
        .await;
        assert_eq!(seeded.snapshot().unwrap().option_source, "thetadata");
    }

    // A port nothing listens on: bound, read, released.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let base_url = format!("http://127.0.0.1:{port}/v3");
    let started = std::time::Instant::now();
    let state = app_with(
        config_for(&base_url, GreeksMode::ThetaData, state_dir),
        &fixtures_csv(),
    )
    .await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "connection refused should be instant"
    );

    let snapshot = wire(&service::market_snapshot(&state).unwrap());
    assert_eq!(snapshot["spot_source"], "cache", "{snapshot}");
    assert_eq!(snapshot["option_source"], "cache", "{snapshot}");
    let degraded = snapshot["degraded"].to_string();
    assert!(
        degraded.contains(&format!("Theta Terminal is not running at {base_url}")),
        "{degraded}"
    );
    // The cache is never Theta Data's greeks, whatever the setting says.
    assert_eq!(snapshot["greeks_mode"], "thetadata");
    for leg in all_legs(&open_trades(&state)) {
        assert_eq!(leg["greeks_source"], all_computed(), "{leg}");
    }
    let status = state.thetadata.as_ref().unwrap().status();
    assert!(status.unreachable, "{status:?}");
}

/// No Indices subscription: the index snapshot is a 471, so the spot comes
/// from the next rung while the options are still Theta Data's.
#[tokio::test]
async fn no_indices_subscription_moves_only_the_spot() {
    let fake = fake().await;
    let state = app(&fake, GreeksMode::Computed).await;
    assert_eq!(state.snapshot().unwrap().spot_source, "thetadata");

    fake.set_indices_tier(IndicesTier::None);
    state.market.refresh_once().await.expect("a refresh");
    let snapshot = wire(&service::market_snapshot(&state).unwrap());
    assert_eq!(snapshot["spot_source"], "cache", "{snapshot}");
    assert_eq!(snapshot["option_source"], "thetadata", "{snapshot}");
    let degraded = snapshot["degraded"].to_string();
    assert!(
        degraded.contains("your Theta Data subscription does not include real-time index data"),
        "{degraded}"
    );
}

// -------------------------------------------------------- displayed greeks

/// `thetadata` mode on Options Standard: every live leg shows Theta Data's
/// delta, theta and vega (in Wingspan's units) and Wingspan's own gamma —
/// which is exactly the computed-mode gamma — and the trades and the
/// portfolio say so per greek. Marks and IVs do not move.
#[tokio::test]
async fn displayed_greeks_come_from_theta_data_per_greek_on_options_standard() {
    let fake = fake().await;
    let computed = app(&fake, GreeksMode::Computed).await;
    let thetadata = app(&fake, GreeksMode::ThetaData).await;
    assert!(greeks_requests(&fake) > 0, "thetadata mode asks for greeks");
    assert!(
        !fake
            .requests_to(Endpoint::OptionSnapshotGreeksFirstOrder)
            .is_empty(),
        "Options Standard falls back to first_order"
    );

    let snapshot = wire(&service::market_snapshot(&thetadata).unwrap());
    assert_eq!(snapshot["greeks_mode"], "thetadata");

    let by_code = |trades: &Value| -> BTreeMap<String, Value> {
        all_legs(trades)
            .into_iter()
            .map(|leg| {
                (
                    leg["contract"]["tos_code"].as_str().unwrap().to_owned(),
                    leg,
                )
            })
            .collect()
    };
    let computed_trades = open_trades(&computed);
    let theta_trades = open_trades(&thetadata);
    let computed_legs = by_code(&computed_trades);
    let theta_legs = by_code(&theta_trades);
    assert_eq!(
        computed_legs.keys().collect::<Vec<_>>(),
        theta_legs.keys().collect::<Vec<_>>()
    );
    for (code, leg) in &theta_legs {
        let model = &computed_legs[code];
        let hint = fake_quote(&fake, &contract_of(leg))
            .greeks_hint
            .expect("a live fixture quote carries greeks");
        assert_eq!(leg["greeks_source"], standard(), "{code}");
        let g = &leg["greeks"];
        assert!(same(g["delta"].as_f64(), hint.delta), "{code}: {g}");
        assert!(
            same(g["theta"].as_f64(), hint.theta.map(|t| t / 365.0)),
            "{code}: theta per calendar day as the wire said it: {g}"
        );
        assert!(
            same(g["vega"].as_f64(), hint.vega.map(|v| v / 100.0)),
            "{code}: vega divided by 100: {g}"
        );
        assert_eq!(
            g["gamma"], model["greeks"]["gamma"],
            "{code}: gamma computed"
        );
        // Prices and our own IV are the quote's, whatever the greeks mode.
        for key in ["mark", "bid", "ask", "iv", "quote_as_of"] {
            assert_eq!(leg[key], model[key], "{code}: {key}");
        }
        assert_ne!(
            g["delta"], model["greeks"]["delta"],
            "{code}: the mode did something"
        );
    }

    for trade in theta_trades["trades"].as_array().unwrap() {
        if trade["legs"].as_array().unwrap().is_empty() {
            assert_eq!(trade["greeks_source"], all_computed(), "{trade}");
        } else {
            assert_eq!(trade["greeks_source"], standard(), "{}", trade["name"]);
        }
        // A trade's greeks are the sum of its legs' displayed greeks.
        let legs = trade["legs"].as_array().unwrap();
        let sum = |greek: &str| -> f64 {
            legs.iter()
                .map(|l| {
                    l["greeks"][greek].as_f64().unwrap()
                        * l["qty"].as_f64().unwrap()
                        * l["contract"]["multiplier"].as_f64().unwrap()
                })
                .sum()
        };
        for greek in ["delta", "gamma", "theta", "vega"] {
            let total = trade["greeks"][greek].as_f64().unwrap();
            assert!(
                (total - sum(greek)).abs() <= 1e-6 * total.abs().max(1.0),
                "{} {greek}: {total} vs {}",
                trade["name"],
                sum(greek)
            );
        }
    }
    for trade in computed_trades["trades"].as_array().unwrap() {
        assert_eq!(trade["greeks_source"], all_computed(), "{trade}");
    }
    assert_eq!(theta_trades["portfolio_all"]["greeks_source"], standard());
    assert_eq!(
        computed_trades["portfolio_all"]["greeks_source"],
        all_computed()
    );
    // P&L does not depend on where a greek came from.
    for key in ["pnl_open", "pnl_total", "count"] {
        assert_eq!(
            theta_trades["portfolio_all"][key],
            computed_trades["portfolio_all"][key]
        );
    }
}

/// Weighted vega is the displayed vega under the same weights as before.
#[tokio::test]
async fn weighted_vega_uses_theta_data_vega_with_the_same_weights() {
    let fake = fake().await;
    let state = app(&fake, GreeksMode::ThetaData).await;
    let trades = open_trades(&state);
    let params = state.params.weighted_vega;
    let reference = match params.reference {
        wingspan_pricing::VegaReference::FixedDays(days) => days,
        wingspan_pricing::VegaReference::FrontExpiry => {
            panic!("the default reference is a fixed tenor, not the front expiry")
        }
    };
    let mut expected = 0.0;
    for leg in all_legs(&trades) {
        let contract = contract_of(&leg);
        let qty = i32::try_from(leg["qty"].as_i64().unwrap()).unwrap();
        let weight = wingspan_pricing::weighted_vega::leg_vega_weight(
            &wingspan_pricing::PositionLeg::new(contract, qty),
            now(),
            reference,
            params.exponent,
        );
        expected += leg["greeks"]["vega"].as_f64().unwrap()
            * f64::from(qty)
            * leg["contract"]["multiplier"].as_f64().unwrap()
            * weight;
    }
    let got = trades["portfolio_all"]["weighted_vega"].as_f64().unwrap();
    assert!(
        (got - expected).abs() <= 1e-6 * expected.abs().max(1.0),
        "{got} vs {expected}"
    );
    assert_eq!(
        trades["portfolio_all"]["greeks_source"]["vega"],
        "thetadata"
    );

    // …and it is not the computed number.
    let computed = app(&fake, GreeksMode::Computed).await;
    let model = open_trades(&computed)["portfolio_all"]["weighted_vega"]
        .as_f64()
        .unwrap();
    assert!((model - got).abs() > 1e-6, "{model} == {got}");
}

/// Options Pro answers `/greeks/all`, so gamma is Theta Data's too.
#[tokio::test]
async fn options_pro_gets_gamma_from_theta_data_too() {
    let fake = fake_with(
        FakeTerminalConfig {
            options_tier: OptionsTier::Pro,
            ..FakeTerminalConfig::default()
        },
        &fixtures_csv(),
    )
    .await;
    let state = app(&fake, GreeksMode::ThetaData).await;
    assert!(fake
        .requests_to(Endpoint::OptionSnapshotGreeksFirstOrder)
        .is_empty());
    let trades = open_trades(&state);
    for leg in all_legs(&trades) {
        let hint = fake_quote(&fake, &contract_of(&leg)).greeks_hint.unwrap();
        assert_eq!(leg["greeks_source"], pro(), "{leg}");
        assert!(same(leg["greeks"]["gamma"].as_f64(), hint.gamma), "{leg}");
    }
    assert_eq!(trades["portfolio_all"]["greeks_source"], pro());
}

/// No greeks subscription at all: quotes still Theta Data's, every greek
/// computed, and health says why — once.
#[tokio::test]
async fn no_greeks_subscription_keeps_the_quotes_and_computes_every_greek() {
    let fake = fake_with(
        FakeTerminalConfig {
            options_tier: OptionsTier::Value,
            ..FakeTerminalConfig::default()
        },
        &fixtures_csv(),
    )
    .await;
    let state = app(&fake, GreeksMode::ThetaData).await;
    let snapshot = state.snapshot().unwrap();
    assert_eq!(snapshot.option_source, "thetadata");
    for leg in all_legs(&open_trades(&state)) {
        assert_eq!(leg["greeks_source"], all_computed(), "{leg}");
    }
    let status = state.thetadata.as_ref().unwrap().status();
    assert!(
        status
            .greeks_error
            .as_deref()
            .is_some_and(|e| e.contains("does not include option greeks")),
        "{status:?}"
    );
    // Sticky: a second refresh asks for no greeks at all.
    let before = greeks_requests(&fake);
    state.market.refresh_once().await.unwrap();
    assert_eq!(greeks_requests(&fake), before);
}

/// With no XSP quotes to be had, an XSP leg takes its SPXW proxy's Theta Data
/// greeks at the proxy scale (0.1): the Model ticket's numbers for one XSP contract are exactly a
/// tenth of its proxy's, with the same per-greek sources.
#[tokio::test]
async fn an_xsp_leg_takes_its_proxys_theta_data_greeks_at_a_tenth() {
    let fake = fake().await;
    fake.refuse_symbol("XSP");
    let state = app(&fake, GreeksMode::ThetaData).await;

    // An SPXW expiry and a strike that is a whole XSP strike.
    let listing = wire(
        &service::chain_expirations(&state, dto::ChainExpirationsRequest::default())
            .await
            .unwrap(),
    );
    let spxw = listing["expirations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["root"] == "SPXW" && e["dte"].as_i64().unwrap() >= 7)
        .expect("an SPXW expiry a week out")
        .clone();
    let expiry = spxw["expiry"].as_str().unwrap().to_owned();
    let spot = state.snapshot().unwrap().spot.last;
    let strike = (spot / rust_decimal::Decimal::from(50)).round() * rust_decimal::Decimal::from(50);
    let strike: f64 = strike.to_string().parse().unwrap();

    let spxw_leg = json!({
        "contract": { "root": "SPXW", "expiry": expiry, "settlement": "pm",
                      "strike": strike, "right": "put" },
        "qty": 1
    });
    let xsp_leg = json!({
        "contract": { "underlying": "XSP", "root": "XSP", "expiry": expiry, "settlement": "pm",
                      "strike": strike / 10.0, "right": "put" },
        "qty": 1
    });
    let registered = service::set_model_contracts(
        &state,
        serde_json::from_value(json!({
            "contracts": [spxw_leg["contract"].clone(), xsp_leg["contract"].clone()]
        }))
        .unwrap(),
    )
    .await
    .expect("registered");
    let registered = wire(&registered);
    assert!(
        registered["missing"].as_array().unwrap().is_empty(),
        "{registered}"
    );

    let ticket = |leg: &Value| {
        let request: dto::PortfolioRequest =
            serde_json::from_value(json!({ "ids": [], "model_legs": [leg] })).unwrap();
        wire(&service::portfolio_for(&state, &request).expect("the ticket"))
    };
    let spxw = ticket(&spxw_leg);
    let xsp = ticket(&xsp_leg);
    assert_eq!(spxw["greeks_source"], standard(), "{spxw}");
    assert_eq!(xsp["greeks_source"], standard(), "{xsp}");
    for greek in ["delta", "gamma", "theta", "vega"] {
        let proxy = spxw["greeks"][greek].as_f64().unwrap();
        let own = xsp["greeks"][greek].as_f64().unwrap();
        assert!(close(own, proxy * 0.1), "{greek}: {own} vs 0.1 × {proxy}");
    }
    // And the proxy's are Theta Data's own numbers × 100 (qty × multiplier).
    let proxy_contract = OptionContract {
        underlying: "SPX".into(),
        root: "SPXW".into(),
        expiry: expiry.parse().unwrap(),
        settlement: wingspan_core::contract::Settlement::Pm,
        strike: rust_decimal::Decimal::try_from(strike).unwrap(),
        right: wingspan_core::contract::Right::Put,
        multiplier: 100,
    };
    let hint = fake_quote(&fake, &proxy_contract).greeks_hint.unwrap();
    assert!(close(
        spxw["greeks"]["delta"].as_f64().unwrap(),
        hint.delta.unwrap() * 100.0
    ));
    assert!(close(
        spxw["greeks"]["vega"].as_f64().unwrap(),
        hint.vega.unwrap() / 100.0 * 100.0
    ));
}

/// XSP quoted as itself: the ticket's greeks for one XSP contract are Theta
/// Data's own hint for that contract, in SPX points (delta × 0.1, theta and
/// vega as they are), and its chain carries its own volume with the hint in
/// XSP points.
#[tokio::test]
async fn an_xsp_leg_on_its_own_quote_takes_its_own_theta_data_greeks() {
    let fake = fake().await;
    let state = app(&fake, GreeksMode::ThetaData).await;
    let request = dto::ChainExpirationsRequest {
        underlying: Some("XSP".into()),
    };
    let listing = wire(&service::chain_expirations(&state, request).await.unwrap());
    assert_eq!(listing["underlying"], "XSP");
    let expiry = listing["expirations"]
        .as_array()
        .unwrap()
        .iter()
        .inspect(|e| {
            assert_eq!(
                (&e["root"], &e["settlement"]),
                (&json!("XSP"), &json!("pm"))
            );
        })
        .find(|e| e["dte"].as_i64().unwrap() >= 7)
        .expect("an XSP expiry a week out")["expiry"]
        .clone();
    let chain: dto::OptionChainRequest =
        serde_json::from_value(json!({ "expiry": expiry, "root": "XSP", "underlying": "XSP" }))
            .unwrap();
    let chain = wire(&service::option_chain(&state, chain).await.unwrap());
    assert!(chain.get("priced_from").is_none(), "{chain}");
    let fixture = fake.fixture();
    let level = fixture.history_spot_of("XSP", now()).unwrap();
    let row = chain["rows"]
        .as_array()
        .unwrap()
        .iter()
        .min_by(|a, b| {
            let gap = |r: &Value| (r["strike"].as_f64().unwrap() - level).abs();
            gap(a).total_cmp(&gap(b))
        })
        .unwrap();
    let put = &row["put"];
    let contract = contract_of(put);
    let quote = fixture.quote_at_spot(&contract, level, now());
    let hint = quote.greeks_hint.unwrap();
    assert!(put["volume"].is_u64(), "{put}");
    let greek = |of: &Value, name: &str| of["greeks"][name].as_f64().unwrap();
    assert!(
        (greek(put, "delta") - hint.delta.unwrap()).abs() < 1e-3,
        "{put} vs {hint:?}"
    );

    let leg = json!({
        "contract": { "underlying": "XSP", "root": "XSP", "expiry": expiry,
                      "settlement": "pm", "strike": row["strike"], "right": "put" },
        "qty": 1
    });
    let registered = serde_json::from_value(json!({ "contracts": [leg["contract"]] })).unwrap();
    service::set_model_contracts(&state, registered)
        .await
        .unwrap();
    let ticket: dto::PortfolioRequest =
        serde_json::from_value(json!({ "ids": [], "model_legs": [leg] })).unwrap();
    let ticket = wire(&service::portfolio_for(&state, &ticket).unwrap());
    assert_eq!(ticket["greeks_source"], standard(), "{ticket}");
    assert!(
        close(greek(&ticket, "delta"), greek(put, "delta") * 0.1 * 100.0),
        "{ticket} vs {put}"
    );
    for name in ["theta", "vega"] {
        assert!(
            close(greek(&ticket, name), greek(put, name) * 100.0),
            "{name}: {ticket} vs {put}"
        );
    }
}

// --------------------------------------------------------------- the chain

/// The chain carries Theta Data's volume and open interest, and — in
/// `thetadata` mode — its greeks per row with per-greek flags, on SPX and,
/// scaled into XSP's own terms, on the XSP chain built from the same expiry
/// when the terminal refuses XSP.
#[tokio::test]
async fn the_chain_has_volume_open_interest_and_flagged_greeks() {
    let fake = fake().await;
    fake.refuse_symbol("XSP");
    let state = app(&fake, GreeksMode::ThetaData).await;
    let listing = wire(
        &service::chain_expirations(&state, dto::ChainExpirationsRequest::default())
            .await
            .unwrap(),
    );
    let expiry = listing["expirations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["root"] == "SPXW" && e["dte"].as_i64().unwrap() >= 7)
        .expect("an SPXW expiry")
        .clone();
    let request = |underlying: Option<&str>| -> dto::OptionChainRequest {
        serde_json::from_value(json!({
            "expiry": expiry["expiry"], "root": "SPXW", "underlying": underlying
        }))
        .unwrap()
    };
    let chain = wire(&service::option_chain(&state, request(None)).await.unwrap());
    assert_eq!(chain["source"], "thetadata", "{}", chain["source"]);
    assert_eq!(chain["greeks_source"], standard());
    let rows = chain["rows"].as_array().unwrap();
    assert!(rows.len() > 4);
    let mut solved = 0;
    for row in rows {
        for side in ["call", "put"] {
            let quote = &row[side];
            if quote.is_null() {
                continue;
            }
            let strike = row["strike"].as_f64().unwrap() as u64;
            assert_eq!(
                quote["volume"].as_u64(),
                Some(((strike / 5) % 11) * 17),
                "{quote}"
            );
            assert_eq!(
                quote["open_interest"].as_u64(),
                Some(((strike / 5) % 13) * 101),
                "{quote}"
            );
            if quote["greeks"].is_null() {
                assert_eq!(quote["greeks_source"], Value::Null, "{quote}");
                continue;
            }
            solved += 1;
            assert_eq!(quote["greeks_source"], standard(), "{quote}");
            let contract = contract_of(quote);
            let hint = fake_quote(&fake, &contract).greeks_hint.unwrap();
            assert!(
                same(quote["greeks"]["delta"].as_f64(), hint.delta),
                "{quote}"
            );
            assert!(
                same(
                    quote["greeks"]["vega"].as_f64(),
                    hint.vega.map(|v| v / 100.0)
                ),
                "{quote}"
            );
        }
    }
    assert!(solved > 0);

    // The XSP view: own terms (delta × 1, gamma × 10, theta and vega ÷ 10)
    // of the same Theta Data numbers, flags carried through.
    let xsp = wire(
        &service::option_chain(&state, request(Some("XSP")))
            .await
            .unwrap(),
    );
    assert_eq!(xsp["greeks_source"], standard());
    assert_eq!(xsp["priced_from"], "SPXW");
    assert!(
        xsp["degraded"]
            .to_string()
            .contains("XSP chain built from SPXW ÷ 10 (thetadata"),
        "{}",
        xsp["degraded"]
    );
    let spx_by_strike: BTreeMap<String, &Value> = rows
        .iter()
        .map(|r| (format!("{}", r["strike"].as_f64().unwrap() / 10.0), r))
        .collect();
    let mut compared = 0;
    for row in xsp["rows"].as_array().unwrap() {
        let key = format!("{}", row["strike"].as_f64().unwrap());
        let Some(spx) = spx_by_strike.get(&key) else {
            continue;
        };
        for side in ["call", "put"] {
            let (own, proxy) = (&row[side], &spx[side]);
            if own.is_null() || own["greeks"].is_null() {
                continue;
            }
            compared += 1;
            assert_eq!(own["greeks_source"], proxy["greeks_source"]);
            assert_eq!(own["volume"], Value::Null, "the SPX contract's, not XSP's");
            let (o, p) = (&own["greeks"], &proxy["greeks"]);
            assert!(close(
                o["delta"].as_f64().unwrap(),
                p["delta"].as_f64().unwrap()
            ));
            assert!(close(
                o["gamma"].as_f64().unwrap(),
                p["gamma"].as_f64().unwrap() * 10.0
            ));
            assert!(close(
                o["theta"].as_f64().unwrap(),
                p["theta"].as_f64().unwrap() / 10.0
            ));
            assert!(close(
                o["vega"].as_f64().unwrap(),
                p["vega"].as_f64().unwrap() / 10.0
            ));
        }
    }
    assert!(compared > 0);

    // Computed mode: the same chain, every greek ours.
    let computed = app(&fake, GreeksMode::Computed).await;
    let chain = wire(
        &service::option_chain(&computed, request(None))
            .await
            .unwrap(),
    );
    assert_eq!(chain["greeks_source"], all_computed());
    for row in chain["rows"].as_array().unwrap() {
        for side in ["call", "put"] {
            let quote = &row[side];
            if !quote.is_null() && !quote["greeks"].is_null() {
                assert_eq!(quote["greeks_source"], all_computed());
            }
        }
    }
}

// -------------------------------------------------------- the risk graph

/// The user's decision: the risk graph, its T+0 greek strip and every
/// what-if stay modeled. The response is byte-identical between the modes.
#[tokio::test]
async fn the_risk_graph_is_byte_identical_between_the_two_modes() {
    let fake = fake().await;
    let computed = app(&fake, GreeksMode::Computed).await;
    let thetadata = app(&fake, GreeksMode::ThetaData).await;
    // The modes really differ where they should.
    assert_ne!(
        open_trades(&computed)["portfolio_all"]["greeks"],
        open_trades(&thetadata)["portfolio_all"]["greeks"]
    );

    let request: dto::RiskGraphRequest =
        serde_json::from_value(json!({ "trade_ids": [] })).unwrap();
    let a =
        serde_json::to_string(&service::risk_graph(&computed, request.clone()).unwrap()).unwrap();
    let b = serde_json::to_string(&service::risk_graph(&thetadata, request).unwrap()).unwrap();
    let graph: Value = serde_json::from_str(&a).unwrap();
    assert!(!graph["t0_greeks"].is_null(), "the default dates draw T+0");
    assert_eq!(a, b, "the risk graph moved with the greeks setting");

    let what_if: dto::WhatIfRequest = serde_json::from_value(json!({
        "trade_ids": [], "price": 7500.0, "date": "2026-09-30"
    }))
    .unwrap();
    let a = serde_json::to_string(&service::what_if(&computed, what_if.clone()).unwrap()).unwrap();
    let b = serde_json::to_string(&service::what_if(&thetadata, what_if).unwrap()).unwrap();
    assert_eq!(a, b, "a what-if moved with the greeks setting");
}

// ------------------------------------------------------------ time travel

/// Travel to a past instant through Theta Data's history and back: the
/// snapshot is the market at T (every quote stamped T), the listing is the
/// one at T, an expired leg settles on the close the terminal reports, and
/// Live is the live market again.
#[tokio::test]
async fn time_travel_through_theta_data_and_back() {
    // The fixture book plus a weekly SPXW put that expired on 2026-08-21
    // with nothing recording its close.
    let dir = demo::scratch_dir();
    let csv = dir.join("legs.csv");
    let mut text = std::fs::read_to_string(fixtures_csv()).unwrap();
    text.push_str(
        "9,Weekly,,BUY,1,2026-08-20,60.00,,,,Open,1.00,2026-08-21,SPXW260821P7800,\
         1x 7800P AUG26,Weekly 2026-08-20||2026-08-20 09:00:00\n",
    );
    std::fs::write(&csv, text).unwrap();
    let fake = fake_with(FakeTerminalConfig::default(), &csv).await;
    let state = app_with(
        config_for(&fake.base_url(), GreeksMode::ThetaData, dir.join("state")),
        &csv,
    )
    .await;
    assert_eq!(state.snapshot().unwrap().option_source, "thetadata");

    let at = ny(2026, 8, 25, 12, 0);
    let time = go_to(&state, at).await;
    assert_eq!(time["live"], false, "{time}");
    assert_eq!(time["at"], rfc(at));
    assert_eq!(state.travelling_at(), Some(at));

    let snapshot = state.snapshot().unwrap();
    assert_eq!(snapshot.as_of, at);
    assert_eq!(snapshot.spot_source, "thetadata");
    assert_eq!(snapshot.option_source, "thetadata");
    assert_eq!(snapshot.spot.as_of, at);
    assert!(!snapshot.quotes.is_empty());
    assert!(snapshot.quotes.iter().all(|q| q.as_of == at));
    let level = (fake.fixture().history_spot(at) * 100.0).round() / 100.0;
    assert_eq!(
        snapshot.spot.last.to_string().parse::<f64>().unwrap(),
        level
    );
    let dto_snapshot = wire(&service::market_snapshot(&state).unwrap());
    assert_eq!(dto_snapshot["historical"], true);
    // History greeks are Theta Data's in thetadata mode as well.
    assert!(!fake
        .requests_to(Endpoint::OptionHistoryGreeksFirstOrder)
        .is_empty());
    let trades = open_trades(&state);
    assert_eq!(trades["portfolio_all"]["greeks_source"], standard());

    // The listing at T: nothing before the 25th, and expiries the present
    // has already seen expire.
    let listing = wire(
        &service::chain_expirations(&state, dto::ChainExpirationsRequest::default())
            .await
            .unwrap(),
    );
    let expiries: Vec<NaiveDate> = listing["expirations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["expiry"].as_str().unwrap().parse().unwrap())
        .collect();
    assert!(
        expiries.iter().all(|e| *e >= day(2026, 8, 25)),
        "{expiries:?}"
    );
    assert!(
        expiries.iter().any(|e| *e < day(2026, 8, 31)),
        "{expiries:?}"
    );
    assert!(!fake
        .requests_to(Endpoint::OptionListContractsQuote)
        .is_empty());

    // The weekly expired on the 21st: closed on its expiry, settled on the
    // SPX close Theta Data reports for that day — no estimate warning.
    let closed = wire(&service::trades_closed(&state).unwrap());
    let weekly = closed["trades"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "Weekly")
        .unwrap_or_else(|| panic!("{closed}"))
        .clone();
    assert_eq!(weekly["closed_on"], "2026-08-21", "{weekly}");
    assert!(
        weekly["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .all(|w| w["code"] != "expired_leg_unknown_settlement"),
        "{weekly}"
    );
    let expected = (fake.fixture().history_spot(ny(2026, 8, 21, 16, 0)) * 100.0).round() / 100.0;
    let print = state
        .closes()
        .for_underlying("SPX")
        .print_at(day(2026, 8, 21), Some(at))
        .expect("a close backfilled from Theta Data");
    assert!(print.is_final);
    assert!(
        (print.level - expected).abs() < 1e-9,
        "{print:?} vs {expected}"
    );
    assert!(!fake.requests_to(Endpoint::IndexHistoryEod).is_empty());

    // And back.
    let time = go(&state, json!({ "live": true })).await.unwrap();
    assert_eq!(time["live"], true);
    assert!(state.travelling_at().is_none());
    let snapshot = state.snapshot().unwrap();
    assert_eq!(snapshot.as_of, now());
    assert_eq!(
        wire(&service::market_snapshot(&state).unwrap())["historical"],
        false
    );
}

/// An instant the subscription cannot serve is refused with Theta Data's
/// sentence in New York time, and the app stays where it was.
#[tokio::test]
async fn an_instant_before_the_subscription_is_refused_and_stays_put() {
    let fake = fake().await;
    let state = app(&fake, GreeksMode::Computed).await;
    // Indices Standard starts on 2022-01-01.
    let err = go(&state, json!({ "date": "2021-06-01", "time": "12:00" }))
        .await
        .expect_err("before the subscription");
    assert_eq!(
        (err.status(), err.slug),
        (422, "no-history"),
        "{}",
        err.detail
    );
    assert!(err.detail.contains("New York time"), "{}", err.detail);
    assert!(err.detail.contains("2021-06-01 12:00"), "{}", err.detail);
    assert!(state.travelling_at().is_none());
    assert_eq!(state.snapshot().unwrap().as_of, now());
}

// -------------------------------------------------------------- settings

/// The Settings card's patch: a valid URL is written canonical, a bad one is
/// refused with the sentence and nothing is written, and what was written
/// loads back into the same config.
#[test]
fn the_settings_patch_validates_and_canonicalises_the_base_url() {
    let dir = tempfile::tempdir().unwrap();
    let base = Config::default();
    let patch: settings::SettingsPatch = serde_json::from_value(json!({
        "thetadata": { "base_url": "http://localhost:25503", "greeks": "thetadata" }
    }))
    .unwrap();
    let path = settings::write_patch_in(dir.path(), &base, &patch).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("base_url = \"http://localhost:25503/v3\""),
        "{text}"
    );
    assert!(text.contains("greeks = \"thetadata\""), "{text}");
    let loaded: Config = toml::from_str(&text).unwrap();
    assert_eq!(loaded.thetadata, settings::apply(&base, &patch).thetadata);

    let bad: settings::SettingsPatch = serde_json::from_value(json!({
        "thetadata": { "base_url": "http://127.0.0.1:25503/v3/terminal/shutdown" }
    }))
    .unwrap();
    let err = settings::write_patch_in(dir.path(), &base, &bad).unwrap_err();
    assert!(
        err.starts_with(
            "[thetadata] base_url = \"http://127.0.0.1:25503/v3/terminal/shutdown\" is not usable"
        ),
        "{err}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
}

// --------------------------------------------------- ladders and Diagnostics

/// A hand-written ladder without `thetadata` keeps its order — and the app
/// says so, naming the line to add.
#[tokio::test]
async fn a_configured_ladder_without_thetadata_is_kept_and_explained() {
    let fake = fake().await;
    let mut config = config_for(&fake.base_url(), GreeksMode::Computed, demo::scratch_dir());
    config.market.spot_sources = vec!["schwab".into(), "yfinance".into(), "cache".into()];
    let expected = "[thetadata] is enabled, but [market] spot_sources in wingspan.toml does not \
                    name it, so live prices never come from Theta Data (it is still the \
                    time-travel source). To use it first, set: spot_sources = \
                    [\"thetadata\", \"schwab\", \"yfinance\", \"cache\"]";
    assert_eq!(
        providers::thetadata_ladder_note(&config).as_deref(),
        Some(expected)
    );

    let state = app_with(config, &fixtures_csv()).await;
    assert!(
        state.notes().iter().any(|n| n == expected),
        "{:?}",
        state.notes()
    );
    // The order is the file's: the spot ladder never asks Theta Data (and,
    // with Schwab unconfigured, yfinance off and no cache yet, nothing
    // answers it at all on this first run).
    assert!(fake.requests_to(Endpoint::IndexSnapshotPrice).is_empty());
    assert!(state
        .snapshot()
        .is_none_or(|s| s.spot_source != "thetadata"));
}

fn loaded(config: Config) -> Loaded {
    Loaded {
        config,
        sources: ConfigSources::default(),
        notes: Vec::new(),
        env_values: BTreeMap::new(),
        layers: Layers::user_only(),
    }
}

fn section<'a>(rows: &'a [Check], name: &str) -> Vec<&'a Check> {
    rows.iter().filter(|r| r.section == name).collect()
}

fn row<'a>(rows: &'a [&'a Check], name: &str) -> &'a Check {
    rows.iter()
        .find(|r| r.name == name)
        .unwrap_or_else(|| panic!("no {name} row in {rows:?}"))
}

/// The Diagnostics section: the terminal is reached only under "Run checks",
/// and what it reports is graded `ok`/`warn`, never `FAIL`.
#[tokio::test]
async fn diagnostics_has_a_theta_data_section() {
    let fake = fake().await;
    let dir = tempfile::tempdir().unwrap();
    let config = config_for(
        &fake.base_url(),
        GreeksMode::ThetaData,
        dir.path().join("state"),
    );

    fake.clear_requests();
    let cheap = diagnostics(&loaded(config.clone()), false).await;
    let theta = section(&cheap, "Theta Data");
    let names: Vec<&str> = theta.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "base URL",
            "greeks",
            "terminal",
            "index data",
            "greeks data",
            "spot ladder",
            "option ladder",
            "time travel"
        ]
    );
    assert_eq!(row(&theta, "base URL").detail, fake.base_url());
    assert!(row(&theta, "greeks")
        .detail
        .contains("[thetadata] greeks = \"thetadata\""));
    for name in ["terminal", "index data", "greeks data"] {
        assert_eq!(row(&theta, name).grade, Grade::Note);
        assert!(row(&theta, name).detail.contains("Run checks"));
    }
    assert_eq!(
        row(&theta, "spot ladder").detail,
        "position 1 of 5: thetadata → schwab → tastytrade → yfinance → cache"
    );
    assert!(
        fake.requests().is_empty(),
        "the cheap pass reached the terminal"
    );
    // tastytrade, a default rung switched off on purpose, is a note.
    let tastytrade = section(&cheap, "Providers")
        .into_iter()
        .find(|r| r.name == "tastytrade")
        .expect("a tastytrade provider row");
    assert_eq!(tastytrade.grade, Grade::Note, "{tastytrade:?}");
    // The section sits between State and the yfinance bridge.
    let order: Vec<&str> = cheap.iter().map(|r| r.section).collect();
    let at = |s: &str| order.iter().position(|x| *x == s).unwrap();
    assert!(at("State") < at("Theta Data") && at("Theta Data") < at("yfinance bridge"));

    let asked = diagnostics(&loaded(config.clone()), true).await;
    let theta = section(&asked, "Theta Data");
    assert_eq!(row(&theta, "terminal").grade, Grade::Ok, "{theta:?}");
    assert_eq!(
        row(&theta, "terminal").detail,
        "reachable; MDDS CONNECTED to Theta Data"
    );
    assert_eq!(row(&theta, "index data").grade, Grade::Ok, "{theta:?}");
    let greeks = row(&theta, "greeks data");
    assert_eq!(greeks.grade, Grade::Ok, "{greeks:?}");
    assert!(greeks.detail.contains("Options Standard"), "{greeks:?}");
    assert!(asked.iter().all(|r| r.grade != Grade::Fail), "{asked:?}");

    // A terminal whose login was not accepted: a warning naming the fix.
    fake.set_mdds(MddsStatus::Unverified);
    let asked = diagnostics(&loaded(config.clone()), true).await;
    let theta = section(&asked, "Theta Data");
    let terminal = row(&theta, "terminal");
    assert_eq!(terminal.grade, Grade::Warn, "{terminal:?}");
    assert!(
        terminal.detail.contains("restart the Theta Terminal"),
        "{terminal:?}"
    );

    // Disabled: one note.
    let mut off = config;
    off.thetadata.enabled = false;
    let rows = diagnostics(&loaded(off), false).await;
    let theta = section(&rows, "Theta Data");
    assert_eq!(theta.len(), 1, "{theta:?}");
    assert_eq!(theta[0].grade, Grade::Note);
    assert_eq!(theta[0].detail, "not enabled ([thetadata] enabled = false)");
}

/// A ladder that leaves Theta Data out is a warning row with the note.
#[tokio::test]
async fn diagnostics_warns_when_a_ladder_leaves_theta_data_out() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.yfinance.enabled = false;
    config.market.state_dir = Some(dir.path().join("state"));
    config.market.option_sources = vec!["schwab".into(), "cache".into()];
    let rows = diagnostics(&loaded(config.clone()), false).await;
    let theta = section(&rows, "Theta Data");
    let option = row(&theta, "option ladder");
    assert_eq!(option.grade, Grade::Warn);
    assert_eq!(option.detail, "not in [market] option_sources");
    let ladder = row(&theta, "ladder");
    assert_eq!(ladder.grade, Grade::Warn);
    assert_eq!(
        Some(ladder.detail.as_str()),
        providers::thetadata_ladder_note(&config).as_deref()
    );
}
