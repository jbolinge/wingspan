//! Theta Data over the HTTP transport (since 0.8.0): the additive fields the
//! shared service layer produces reach `/api/v1/*` as documented, in the
//! demo (everything computed) and against the fake Theta Terminal (the
//! provider's greeks, marked as such). What the numbers are is tested in
//! `crates/wingspan-app/tests/thetadata.rs`; this is the socket's half.

use std::sync::Arc;

use serde_json::{json, Value};
use wingspan_app::demo;
use wingspan_app::source::SourceRef;
use wingspan_app::state::{AppOptions, AppState, SavedSourcePolicy};
use wingspan_devserver::testing;
use wingspan_marketdata::testing::thetadata::FakeThetaTerminal;
use wingspan_marketdata::GreeksMode;

async fn get_ok(handle: &testing::ServerHandle, path: &str) -> Value {
    let response = reqwest::get(handle.api(path)).await.expect("request");
    let status = response.status();
    let body = response.text().await.expect("body");
    assert!(status.is_success(), "{path} -> {status}: {body}");
    serde_json::from_str(&body).unwrap_or_else(|e| panic!("{path}: {e}: {body}"))
}

fn all_computed() -> Value {
    json!({ "delta": "computed", "gamma": "computed", "theta": "computed", "vega": "computed" })
}

#[tokio::test]
async fn the_demo_reports_every_greek_as_computed() {
    let handle = testing::demo_server().await;

    let snapshot = get_ok(&handle, "/market/snapshot").await;
    assert_eq!(snapshot["greeks_mode"], "computed", "{snapshot}");

    let trades = get_ok(&handle, "/trades").await;
    let trade = &trades["trades"][0];
    assert_eq!(trade["greeks_source"], all_computed(), "{trade}");
    assert_eq!(trade["legs"][0]["greeks_source"], all_computed(), "{trade}");

    let portfolio = get_ok(&handle, "/portfolio").await;
    assert_eq!(portfolio["greeks_source"], all_computed(), "{portfolio}");

    let response = reqwest::Client::new()
        .post(handle.api("/chain"))
        .json(&json!({ "expiry": "2026-10-16", "root": "SPX" }))
        .send()
        .await
        .expect("request");
    assert!(response.status().is_success());
    let chain: Value = response.json().await.expect("JSON");
    assert_eq!(chain["greeks_source"], all_computed(), "{chain}");
    let row = chain["rows"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| !r["call"]["greeks"].is_null()))
        .expect("a row with greeks");
    assert_eq!(row["call"]["greeks_source"], all_computed(), "{row}");

    // The settings echo travels with the config, nothing secret in it.
    let config = get_ok(&handle, "/config").await;
    assert_eq!(config["thetadata"]["greeks"], "computed", "{config}");
    assert_eq!(config["thetadata"]["base_url"], "http://127.0.0.1:25503/v3");
}

/// A non-demo app on `thetadata` greeks, served over a socket, against the
/// fake terminal: spot and options say `thetadata`, and the greeks Theta
/// Data provides are marked as its own (gamma stays computed on Options
/// Standard).
#[tokio::test]
async fn a_thetadata_app_marks_the_greeks_it_took_from_the_terminal() {
    let csv = demo::fixtures_root().join("legs.csv");
    let book = {
        let mut options = demo::demo_options();
        options.source_override = Some(SourceRef::Csv { path: csv.clone() });
        AppState::build(demo::demo_config(demo::scratch_dir()), options)
            .await
            .expect("the demo book")
            .book()
            .contracts
            .clone()
    };
    let fake = FakeThetaTerminal::start().await;
    fake.list_contracts(&book);

    let mut config = demo::demo_config(demo::scratch_dir());
    config.yfinance.enabled = false;
    config.thetadata.enabled = true;
    config.thetadata.base_url = fake.base_url();
    config.thetadata.greeks = GreeksMode::ThetaData;
    let state: Arc<AppState> = AppState::build(
        config,
        AppOptions {
            demo: false,
            valuation_date: Some(demo::valuation_date()),
            clock: demo::clock(),
            source_override: Some(SourceRef::Csv { path: csv }),
            saved_source: SavedSourcePolicy::Ignore,
            ..AppOptions::default()
        },
    )
    .await
    .expect("the app builds");
    let handle = testing::spawn_server(state).await;

    let snapshot = get_ok(&handle, "/market/snapshot").await;
    assert_eq!(snapshot["spot_source"], "thetadata", "{snapshot}");
    assert_eq!(snapshot["option_source"], "thetadata", "{snapshot}");
    assert_eq!(snapshot["greeks_mode"], "thetadata", "{snapshot}");

    let trades = get_ok(&handle, "/trades").await;
    let ids: Vec<&str> = trades["trades"]
        .as_array()
        .expect("trades")
        .iter()
        .filter_map(|t| t["id"].as_str())
        .collect();
    assert!(!ids.is_empty(), "{trades}");
    let portfolio = get_ok(&handle, &format!("/portfolio?ids={}", ids.join(","))).await;
    let source = &portfolio["greeks_source"];
    // Never "computed" for a greek the provider supplied for every leg, and
    // gamma is the one Options Standard does not carry.
    assert_ne!(source["delta"], "computed", "{portfolio}");
    assert_eq!(source["gamma"], "computed", "{portfolio}");
}
