//! The active underlying, end to end at the service level (since 0.9.0): one
//! symbol group at a time over a whole book, changed in place.
//!
//! The demo market prices SPX, XSP and the made-up stock ACME, and the demo
//! book holds all three. What an ordinary run remembers across a restart is
//! tested over the fake Theta Terminal, since the demo remembers nothing.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use chrono_tz::America::New_York;
use serde_json::{json, Value};
use wingspan_app::error::ApiError;
use wingspan_app::providers::DemoPrices;
use wingspan_app::source::SourceRef;
use wingspan_app::state::{
    AppOptions, AppState, SavedSourcePolicy, ServerEvent, TradesChangedReason,
};
use wingspan_app::{active_underlying, demo, dto, service};
use wingspan_marketdata::testing::thetadata::{fake_now, FakeTerminalConfig, FakeThetaTerminal};
use wingspan_marketdata::{Clock, FixedClock};

// ------------------------------------------------------------------ helpers

const ACME_TRADE: &str = "acme-put-spread-2026-08-25";

fn wire<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("every response DTO serialises")
}

fn day(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

fn ny(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
    New_York
        .with_ymd_and_hms(y, m, d, h, min, 0)
        .single()
        .unwrap()
        .with_timezone(&Utc)
}

fn demo_csv() -> PathBuf {
    demo::demo_book_root().join("legs.csv")
}

/// A clock a test moves.
#[derive(Debug)]
struct Step(Mutex<DateTime<Utc>>);

impl Clock for Step {
    fn now(&self) -> DateTime<Utc> {
        *self.0.lock().unwrap()
    }
}

/// The bundled demo book on the demo market.
async fn demo_book(prices: DemoPrices) -> Arc<AppState> {
    let mut options = demo::demo_options();
    options.demo_prices = prices;
    options.source_override = Some(SourceRef::Csv { path: demo_csv() });
    AppState::build(demo::demo_config(demo::scratch_dir()), options)
        .await
        .expect("the demo book builds")
}

/// An ordinary run (not the demo) priced by the fake terminal at `base_url`,
/// honouring what the last run left in `state_dir`.
async fn ordinary(base_url: &str, state_dir: &Path, options: AppOptions) -> Arc<AppState> {
    let mut config = demo::demo_config(state_dir.to_path_buf());
    config.thetadata.enabled = true;
    config.thetadata.base_url = base_url.to_string();
    config.yfinance.enabled = false;
    AppState::build(
        config,
        AppOptions {
            valuation_date: Some(demo::valuation_date()),
            clock: demo::clock(),
            source_override: Some(SourceRef::Csv { path: demo_csv() }),
            ..options
        },
    )
    .await
    .expect("the app builds")
}

async fn switch(state: &AppState, symbol: &str) -> Result<Value, ApiError> {
    let request = dto::SetUnderlyingRequest {
        symbol: symbol.to_string(),
    };
    service::set_underlying(state, request)
        .await
        .map(|answer| wire(&answer))
}

async fn switched(state: &AppState, symbol: &str) -> Value {
    switch(state, symbol)
        .await
        .unwrap_or_else(|e| panic!("switch to {symbol}: {} {}", e.slug, e.detail))
}

fn trade_ids(trades: &Value) -> Vec<String> {
    trades["trades"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap().to_string())
        .collect()
}

fn whole_book_graph(state: &AppState) -> Value {
    let request = serde_json::from_value(json!({ "trade_ids": [], "points": 41 })).unwrap();
    wire(&service::risk_graph(state, request).unwrap())
}

/// Every answer about the market and the active group.
fn everything(state: &AppState) -> Value {
    json!({
        "snapshot": service::market_snapshot(state).unwrap(),
        "trades": service::trades(state).unwrap(),
        "closed": service::trades_closed(state).unwrap(),
        "graph": whole_book_graph(state),
        "warnings": service::warnings(state),
        "source": service::trade_source(state),
    })
}

/// The snapshot, the book and the remembered symbol: what a refusal must
/// leave alone.
fn footprint(state: &AppState) -> (usize, usize, Value, Option<String>) {
    (
        Arc::as_ptr(&state.snapshot().unwrap()) as usize,
        Arc::as_ptr(&state.book()) as usize,
        wire(&service::underlyings(state)),
        std::fs::read_to_string(active_underlying::path(
            &state.config.market.resolved_state_dir(),
        ))
        .ok(),
    )
}

fn acme(expiry: &str, strike: f64, right: &str) -> Value {
    json!({
        "underlying": "ACME", "root": "ACME", "expiry": expiry,
        "settlement": "pm", "strike": strike, "right": right, "multiplier": 100
    })
}

async fn chain(state: &AppState, body: Value) -> Result<Value, ApiError> {
    service::option_chain(state, serde_json::from_value(body).unwrap())
        .await
        .map(|c| wire(&c))
}

async fn expirations(state: &AppState, underlying: Option<&str>) -> Result<Value, ApiError> {
    let request = dto::ChainExpirationsRequest {
        underlying: underlying.map(str::to_string),
    };
    service::chain_expirations(state, request)
        .await
        .map(|l| wire(&l))
}

// --------------------------------------------------------------- the switch

#[tokio::test]
async fn a_round_trip_restores_every_spx_answer_exactly() {
    let state = demo_book(DemoPrices::Full).await;
    let before = everything(&state);
    assert_eq!(before["trades"]["underlying"], "SPX");
    assert_eq!(before["snapshot"]["product_spots"][0]["symbol"], "XSP");

    let answer = switched(&state, " acme ").await;
    assert_eq!(answer["active"], "ACME");
    assert_eq!(answer["products"], json!(["ACME"]));
    assert_eq!(answer["recent"], json!(["ACME"]));
    assert_eq!(
        answer["underlyings"],
        json!([
            { "symbol": "SPX", "open_trades": 3, "closed_trades": 1 },
            { "symbol": "ACME", "open_trades": 1, "closed_trades": 0 },
        ])
    );
    assert_eq!(
        answer["note"],
        "ACME options are American-style. Wingspan prices them as European, so early exercise \
         and dividends are only approximated; an expired leg is settled in cash at its \
         intrinsic value, and assignment into stock is not modeled."
    );
    let there = everything(&state);
    assert_eq!(there["snapshot"]["spot"]["symbol"], "ACME");
    assert_eq!(there["snapshot"]["spot"]["last"], 187.5);
    assert_eq!(there["trades"]["underlying"], "ACME");
    assert_eq!(trade_ids(&there["trades"]), [ACME_TRADE]);
    assert_eq!(there["closed"]["underlying"], "ACME");
    assert_eq!(there["closed"]["trades"], json!([]));
    assert_eq!(there["graph"]["spot"], 187.5);
    // The source and the warnings are the whole book's, whatever is active.
    assert_eq!(there["source"], before["source"]);
    assert_eq!(there["warnings"], before["warnings"]);

    let answer = switched(&state, "SPXW").await;
    assert_eq!(answer["active"], "SPX");
    assert_eq!(answer["note"], Value::Null);
    assert_eq!(answer["recent"], json!(["ACME"]), "SPX is never a recent");
    assert_eq!(everything(&state), before);
}

#[tokio::test]
async fn a_product_of_the_active_group_and_the_active_symbol_are_no_ops() {
    let state = demo_book(DemoPrices::Full).await;
    let before = footprint(&state);
    let mut events = state.subscribe();
    for symbol in ["SPX", "XSP", "spxw"] {
        assert_eq!(switched(&state, symbol).await["active"], "SPX");
    }
    assert_eq!(footprint(&state), before);
    assert!(events.try_recv().is_err(), "nothing changed, nothing said");
}

#[tokio::test]
async fn a_switch_says_underlying_once_and_forgets_the_model() {
    let state = demo_book(DemoPrices::Full).await;
    let legs = json!({ "contracts": [{
        "underlying": "SPX", "root": "SPX", "expiry": "2026-10-16",
        "settlement": "am", "strike": 7500.0, "right": "put", "multiplier": 100
    }]});
    service::set_model_contracts(&state, serde_json::from_value(legs.clone()).unwrap())
        .await
        .unwrap();
    assert_eq!(state.model_contracts().len(), 1);
    let mut events = state.subscribe();

    switched(&state, "ACME").await;
    assert!(matches!(
        events.try_recv(),
        Ok(ServerEvent::TradesChanged {
            reason: TradesChangedReason::Underlying
        })
    ));
    assert!(state.model_contracts().is_empty());

    // The old symbol's ticket, still in flight from the SPA, is refused.
    let refused = service::set_model_contracts(&state, serde_json::from_value(legs).unwrap())
        .await
        .unwrap_err();
    assert_eq!(refused.slug, "bad-request");
    assert_eq!(
        refused.detail,
        "a modeled contract must be on ACME, not SPX"
    );
}

#[tokio::test]
async fn a_refused_switch_changes_nothing() {
    let fake = FakeThetaTerminal::start().await;
    let dir = demo::scratch_dir();
    let state = ordinary(&fake.base_url(), &dir, AppOptions::default()).await;
    switched(&state, "ACME").await;
    let before = footprint(&state);
    assert!(before.3.is_some(), "the switch was remembered");
    let answers = everything(&state);
    let mut events = state.subscribe();

    for (symbol, slug, says) in [
        ("ZZZZ", "underlying-unavailable", "No price for ZZZZ: "),
        ("VIX", "bad-request", "VIX options are not supported"),
        ("not a symbol", "bad-request", ""),
        ("", "bad-request", ""),
    ] {
        let refused = switch(&state, symbol).await.unwrap_err();
        assert_eq!(refused.slug, slug, "{symbol:?}: {}", refused.detail);
        assert!(refused.detail.starts_with(says), "{}", refused.detail);
        assert_eq!(footprint(&state), before, "{symbol:?}");
    }
    assert_eq!(everything(&state), answers);
    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(event, ServerEvent::TradesChanged { .. }),
            "{event:?}"
        );
    }
    // The next refresh is still the active symbol's.
    state.market.refresh_once().await.unwrap();
    assert_eq!(state.snapshot().unwrap().spot.symbol, "ACME");
}

/// A refresh asked for before the switch and answered after it is the old
/// symbol's: it must not land on the new one.
#[tokio::test]
async fn a_refresh_that_straddles_the_switch_is_discarded() {
    let fake = FakeThetaTerminal::start().await;
    let state = ordinary(
        &fake.base_url(),
        &demo::scratch_dir(),
        AppOptions::default(),
    )
    .await;
    switched(&state, "ACME").await;

    // ACME's refresh hangs on the wire; SPX's snapshot is kept in memory, so
    // the switch back needs nothing from the terminal and overtakes it.
    fake.set_latency(Duration::from_millis(400));
    let refreshing = Arc::clone(&state);
    let refresh = tokio::spawn(async move { refreshing.market.refresh_once().await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    switched(&state, "SPX").await;
    assert!(!refresh.is_finished(), "the refresh is still on the wire");
    let _ = refresh.await.unwrap();

    let snapshot = state.snapshot().unwrap();
    assert_eq!(snapshot.spot.symbol, "SPX");
    assert!(snapshot
        .quotes
        .iter()
        .all(|q| q.contract.underlying != "ACME"));
    assert_eq!(wire(&service::trades(&state).unwrap())["underlying"], "SPX");
}

// ------------------------------------------------------------- the rest of it

#[tokio::test]
async fn underlyings_answers_with_no_market_at_all() {
    let mut config = demo::demo_config(demo::scratch_dir());
    config.thetadata.enabled = false;
    config.yfinance.enabled = false;
    let state = AppState::build(
        config,
        AppOptions {
            clock: demo::clock(),
            source_override: Some(SourceRef::Csv { path: demo_csv() }),
            ..AppOptions::default()
        },
    )
    .await
    .unwrap();
    assert!(state.snapshot().is_none());
    let answer = wire(&service::underlyings(&state));
    assert_eq!(answer["active"], "SPX");
    assert_eq!(answer["products"], json!(["SPX", "XSP"]));
    assert_eq!(answer["underlyings"].as_array().unwrap().len(), 2);

    let refused = switch(&state, "ACME").await.unwrap_err();
    assert_eq!(refused.slug, "underlying-unavailable");
    assert!(
        refused.detail.starts_with("No price for ACME: "),
        "{}",
        refused.detail
    );
    assert_eq!(wire(&service::underlyings(&state)), answer);
}

#[tokio::test]
async fn a_trade_on_another_underlying_says_where_it_is() {
    let state = demo_book(DemoPrices::Full).await;
    let refused = service::portfolio(&state, &[ACME_TRADE.to_string()]).unwrap_err();
    assert_eq!(refused.slug, "not-found");
    assert_eq!(
        refused.detail,
        format!("trade \"{ACME_TRADE}\" is on ACME; switch to ACME to see it")
    );
    switched(&state, "ACME").await;
    assert!(service::portfolio(&state, &[ACME_TRADE.to_string()]).is_ok());
}

#[tokio::test]
async fn the_symbol_survives_a_restart_and_the_demo_and_the_cli_ignore_it() {
    let fake = FakeThetaTerminal::start().await;
    let dir = demo::scratch_dir();
    let url = fake.base_url();
    let state = ordinary(&url, &dir, AppOptions::default()).await;
    assert_eq!(state.underlying(), "SPX");
    assert!(
        !active_underlying::path(&dir).exists(),
        "only a switch writes the file"
    );
    switched(&state, "ACME").await;
    drop(state);
    let kept = std::fs::read_to_string(active_underlying::path(&dir)).unwrap();

    let state = ordinary(&url, &dir, AppOptions::default()).await;
    let answer = wire(&service::underlyings(&state));
    assert_eq!(answer["active"], "ACME");
    assert_eq!(answer["recent"], json!(["ACME"]));
    assert_eq!(state.snapshot().unwrap().spot.symbol, "ACME");
    drop(state);

    for options in [
        AppOptions {
            demo: true,
            ..AppOptions::default()
        },
        AppOptions {
            saved_source: SavedSourcePolicy::Ignore,
            ..AppOptions::default()
        },
        AppOptions {
            remember_underlying: false,
            ..AppOptions::default()
        },
    ] {
        let state = ordinary(&url, &dir, options).await;
        assert_eq!(state.underlying(), "SPX");
        switched(&state, "ACME").await;
        switched(&state, "SPX").await;
        assert_eq!(
            std::fs::read_to_string(active_underlying::path(&dir)).unwrap(),
            kept,
            "neither read nor written"
        );
    }

    // A file that says nothing usable costs one note, not the start.
    std::fs::write(active_underlying::path(&dir), r#"{"symbol":"VIX"}"#).unwrap();
    let state = ordinary(&url, &dir, AppOptions::default()).await;
    assert_eq!(state.underlying(), "SPX");
}

#[tokio::test]
async fn clear_on_another_underlying_drops_every_kept_market() {
    let fake = FakeThetaTerminal::start().await;
    let dir = demo::scratch_dir();
    let state = ordinary(&fake.base_url(), &dir, AppOptions::default()).await;
    switched(&state, "ACME").await;
    state.market.refresh_once().await.unwrap();
    assert!(dir.join("snapshot.json").exists());
    assert!(dir.join("snapshot-ACME.json").exists());

    // A new source keeps the active symbol: its book is seen through ACME.
    let csv = dir.join("other.csv");
    let only_spx: String = std::fs::read_to_string(demo_csv())
        .unwrap()
        .lines()
        .filter(|l| !l.contains("ACME"))
        .fold(String::new(), |all, line| all + line + "\n");
    std::fs::write(&csv, only_spx).unwrap();
    state
        .set_source(wingspan_app::source::SourceRequest::Csv { path: csv })
        .await
        .expect("the new source loads");
    assert!(!dir.join("snapshot.json").exists());
    let answer = wire(&service::underlyings(&state));
    assert_eq!(answer["active"], "ACME");
    assert_eq!(
        answer["underlyings"],
        json!([
            { "symbol": "SPX", "open_trades": 3, "closed_trades": 1 },
            { "symbol": "ACME", "open_trades": 0, "closed_trades": 0 },
        ])
    );
    let trades = wire(&service::trades(&state).unwrap());
    assert_eq!(trades["trades"], json!([]));
    assert_eq!(state.snapshot().unwrap().spot.symbol, "ACME");
    switched(&state, "SPX").await;
    assert_eq!(trade_ids(&wire(&service::trades(&state).unwrap())).len(), 3);
}

#[tokio::test]
async fn acme_legs_commit_into_a_model_account_at_the_third_fee() {
    let mut config = demo::demo_config(demo::scratch_dir());
    config.trades.root = None;
    let options = AppOptions {
        source_override: None,
        ..demo::demo_options()
    };
    let state = AppState::build(config, options).await.unwrap();
    let create = serde_json::from_value(json!({
        "name": "Lab", "fee_per_contract_other": 0.5
    }))
    .unwrap();
    service::create_account(&state, create).await.unwrap();
    switched(&state, "ACME").await;

    let commit = json!({
        "legs": [
            { "contract": acme("2026-10-16", 180.0, "put"), "qty": -2, "price": 7.5 },
            { "contract": acme("2026-10-16", 170.0, "put"), "qty": 2, "price": 4.5 },
        ],
        "new_trade_name": "Dip", "dry_run": false
    });
    let done = service::commit_model(&state, serde_json::from_value(commit).unwrap())
        .await
        .unwrap();
    assert!(wire(&done)["committed"].as_bool().unwrap());
    let trades = wire(&service::trades(&state).unwrap());
    assert_eq!(trade_ids(&trades), ["dip-2026-08-31"]);
    assert_eq!(trades["trades"][0]["fees"], 2.0, "4 contracts at $0.50");

    // Under SPX it is counted, not listed.
    let answer = switched(&state, "SPX").await;
    assert_eq!(answer["underlyings"][1]["open_trades"], 1);
    assert_eq!(
        trade_ids(&wire(&service::trades(&state).unwrap())),
        Vec::<String>::new()
    );
}

// ------------------------------------------------------------- time travel

#[tokio::test]
async fn a_switch_while_travelling_keeps_the_instant() {
    let state = demo_book(DemoPrices::Full).await;
    let at = ny(2026, 8, 27, 11, 0);
    let go = |body: Value| serde_json::from_value::<dto::TimeTravelRequest>(body).unwrap();
    service::set_time_travel(&state, go(json!({ "at": at.to_rfc3339() })))
        .await
        .unwrap();
    let there = |state: &AppState| {
        (
            wire(&service::time_travel(state)),
            state.snapshot().unwrap().as_of,
        )
    };
    let time = there(&state);
    let spx = everything(&state);

    switched(&state, "ACME").await;
    assert_eq!(there(&state), time, "the instant did not move");
    let snapshot = state.snapshot().unwrap();
    assert_eq!(snapshot.spot.symbol, "ACME");
    let live: f64 = 187.5;
    let then: f64 = snapshot.spot.last.to_string().parse().unwrap();
    assert!((then - live).abs() > 0.001, "a past price, not today's");
    let trades = wire(&service::trades(&state).unwrap());
    assert_eq!(trade_ids(&trades), [ACME_TRADE]);
    assert_eq!(trades["trades"][0]["dit"], 2);

    let before = footprint(&state);
    let refused = switch(&state, "ZZZZ").await.unwrap_err();
    assert_eq!(refused.slug, "no-history");
    assert!(
        refused
            .detail
            .starts_with("Option data is not available for ZZZZ at "),
        "{}",
        refused.detail
    );
    assert_eq!(footprint(&state), before);
    assert_eq!(there(&state), time);

    switched(&state, "SPX").await;
    assert_eq!(everything(&state), spx);

    // Live again, on whichever symbol is active by then.
    switched(&state, "ACME").await;
    service::set_time_travel(&state, go(json!({ "live": true })))
        .await
        .unwrap();
    // This session has never seen ACME live, so there is no market until the
    // refresh Live asks for lands — never the past one, and never SPX's.
    assert!(state.snapshot().is_none());
    state.market.refresh_once().await.unwrap();
    let snapshot = wire(&service::market_snapshot(&state).unwrap());
    assert_eq!(snapshot["spot"]["symbol"], "ACME");
    assert_eq!(snapshot["spot"]["last"], live);
}

// -------------------------------------------------------------- settlement

/// Nothing records a stock's close while another symbol is active, so an
/// expired leg settles on the close the history source gives.
#[tokio::test]
async fn an_expired_acme_leg_settles_on_the_backfilled_close() {
    let dir = demo::scratch_dir();
    let csv = dir.join("legs.csv");
    std::fs::write(
        &csv,
        "Trade,Side,Qty,Opened,Open Price,Status,Expiry,OCC Symbol\n\
         Mix,SELL,1,2026-08-10,3.00,Open,2026-08-21,ACME260821C100\n\
         Mix,SELL,1,2026-08-10,3.00,Open,2026-10-16,ACME261016P150\n",
    )
    .unwrap();
    let mut options = demo::demo_options();
    options.source_override = Some(SourceRef::Csv { path: csv });
    let state = AppState::build(demo::demo_config(dir.clone()), options)
        .await
        .unwrap();
    switched(&state, "ACME").await;

    let close = state
        .closes()
        .for_underlying("ACME")
        .print_at(day(2026, 8, 21), None)
        .expect("backfilled");
    let trade = wire(&service::trades(&state).unwrap())["trades"][0].clone();
    let codes: Vec<&str> = trade["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["code"].as_str().unwrap())
        .collect();
    assert!(
        !codes.contains(&"expired_leg_unknown_settlement"),
        "{trade}"
    );
    let live: f64 = trade["legs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|l| l["contract"]["expiry"] == "2026-10-16")
        .map(|l| (3.0 - l["mark"].as_f64().unwrap()) * 100.0)
        .sum();
    let settled = (3.0 - (close.level - 100.0)) * 100.0;
    let total = trade["pnl_total"].as_f64().unwrap() + trade["fees"].as_f64().unwrap();
    assert!(
        (total - (live + settled)).abs() < 1.0,
        "{total} vs {live} + {settled}: {trade}"
    );
    assert!(
        !dir.join("demo").join("closes-ACME.json").exists(),
        "a backfilled close is held in memory"
    );
}

/// On AAPL over the bell the app files no SPX close, so coming back to SPX
/// asks the history source for it, as it does for a stock.
#[tokio::test]
async fn an_spx_leg_that_expired_while_acme_was_active_settles_on_the_official_close() {
    let dir = demo::scratch_dir();
    let csv = dir.join("legs.csv");
    std::fs::write(
        &csv,
        "Trade,Side,Qty,Opened,Open Price,Status,Expiry,OCC Symbol\n\
         Mix,SELL,1,2026-08-10,3.00,Open,2026-08-31,SPXW260831P7800\n\
         Mix,SELL,1,2026-08-10,3.00,Open,2026-10-16,SPXW261016P7000\n",
    )
    .unwrap();
    let clock = Arc::new(Step(Mutex::new(ny(2026, 8, 31, 15, 0))));
    let mut options = demo::demo_options();
    options.valuation_date = None;
    options.clock = clock.clone();
    options.source_override = Some(SourceRef::Csv { path: csv });
    let state = AppState::build(demo::demo_config(dir), options)
        .await
        .unwrap();
    let ledger = state.closes().for_underlying("SPX");
    let expiry = day(2026, 8, 31);
    assert!(!ledger.print_at(expiry, None).unwrap().is_final);

    switched(&state, "ACME").await;
    *clock.0.lock().unwrap() = ny(2026, 9, 1, 11, 0);
    service::reload(&state).await.unwrap();
    assert!(!ledger.has_final_at(expiry, None), "nothing recorded it");
    switched(&state, "SPX").await;

    let close = ledger.print_at(expiry, None).unwrap();
    assert!(close.is_final);
    assert_eq!(close.seen, Some(ny(2026, 8, 31, 16, 0)));
    let trades = wire(&service::trades(&state).unwrap());
    assert!(
        !trades
            .to_string()
            .contains("expired_leg_unknown_settlement"),
        "{trades}"
    );
}

/// 16:05 on Stocks Value: the terminal still serves the 15:50 price. It is
/// neither filed nor settled on as the session's close.
#[tokio::test]
async fn a_delayed_stock_price_after_the_bell_is_not_filed_as_the_close() {
    let now = ny(2026, 8, 31, 16, 5);
    let fake = FakeThetaTerminal::start_with(FakeTerminalConfig {
        clock: Arc::new(FixedClock(now)),
        history_anchor: Some(fake_now()),
        ..FakeTerminalConfig::default()
    })
    .await;
    let dir = demo::scratch_dir();
    let mut config = demo::demo_config(dir.clone());
    config.thetadata.enabled = true;
    config.thetadata.base_url = fake.base_url();
    config.yfinance.enabled = false;
    let options = AppOptions {
        clock: Arc::new(FixedClock(now)),
        source_override: Some(SourceRef::Csv { path: demo_csv() }),
        ..AppOptions::default()
    };
    let state = AppState::build(config, options).await.unwrap();
    switched(&state, "ACME").await;
    let snapshot = state.market.refresh_once().await.unwrap();
    assert_eq!(snapshot.spot.as_of, ny(2026, 8, 31, 15, 50));
    state.observe_snapshot(&snapshot);
    let print = state
        .closes()
        .for_underlying("ACME")
        .print(day(2026, 8, 31))
        .expect("an estimate");
    assert_eq!(
        (print.seen, print.is_final),
        (Some(ny(2026, 8, 31, 15, 50)), false)
    );
}

/// A start with no provider answering, on the stock used last: SPX was priced
/// in the run before, so its book is still one switch away.
#[tokio::test]
async fn offline_a_switch_falls_back_on_the_groups_own_cached_snapshot() {
    let dir = demo::scratch_dir();
    let spot = {
        let fake = FakeThetaTerminal::start().await;
        let state = ordinary(&fake.base_url(), &dir, AppOptions::default()).await;
        let spot = state.snapshot().unwrap().spot.clone();
        switched(&state, "ACME").await;
        state.market.refresh_once().await.unwrap();
        spot
    };
    // Nothing listens on the discard port.
    let state = ordinary("http://127.0.0.1:9", &dir, AppOptions::default()).await;
    assert_eq!(state.underlying(), "ACME");

    let before = footprint(&state);
    let refused = switch(&state, "ZZZZ").await.unwrap_err();
    assert_eq!(refused.slug, "underlying-unavailable");
    assert_eq!(footprint(&state), before, "a refusal still changes nothing");

    switched(&state, "SPX").await;
    let snapshot = state.snapshot().unwrap();
    assert_eq!(snapshot.spot, spot);
    assert_eq!(
        (&*snapshot.spot_source, &*snapshot.option_source),
        ("cache", "cache")
    );
    assert!(
        snapshot
            .degraded
            .iter()
            .any(|d| d.starts_with("cache: cached snapshot from ")),
        "{:?}",
        snapshot.degraded
    );
    let trades = wire(&service::trades(&state).unwrap());
    assert_eq!(trade_ids(&trades).len(), 3);
    // The refresh the switch asks for goes through the cache rung, now SPX's.
    let refreshed = state.market.refresh_once().await.unwrap();
    assert_eq!(refreshed.spot.symbol, "SPX");
}

/// The date rolls while ACME is active: the symbol stays.
#[tokio::test]
async fn a_new_market_date_keeps_the_symbol() {
    let clock = Arc::new(Step(Mutex::new(ny(2026, 8, 31, 12, 0))));
    let mut options = demo::demo_options();
    options.valuation_date = None;
    options.clock = clock.clone();
    options.source_override = Some(SourceRef::Csv { path: demo_csv() });
    let state = AppState::build(demo::demo_config(demo::scratch_dir()), options)
        .await
        .unwrap();
    switched(&state, "ACME").await;
    *clock.0.lock().unwrap() = ny(2026, 9, 1, 12, 0);
    service::reload(&state).await.unwrap();
    let trades = wire(&service::trades(&state).unwrap());
    assert_eq!(trades["underlying"], "ACME");
    assert_eq!(trades["trades"][0]["dte"], 45);
}

// ------------------------------------------------------------- XSP, chains

fn hedge_leg(state: &AppState) -> Value {
    wire(&service::trades(state).unwrap())["trades"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "XSP Hedge")
        .unwrap()["legs"][0]
        .clone()
}

#[tokio::test]
async fn an_xsp_leg_uses_its_own_quote_and_says_so_when_it_cannot() {
    let own = demo_book(DemoPrices::Full).await;
    let leg = hedge_leg(&own);
    assert!(leg.get("priced_from").is_none(), "{leg}");
    let quote = own
        .snapshot()
        .unwrap()
        .quotes
        .iter()
        .find(|q| q.contract.to_tos_code() == "XSP261218P650")
        .cloned()
        .expect("XSP is asked for as itself");
    let mark: f64 = quote.mark.unwrap().to_string().parse().unwrap();
    assert_eq!(leg["mark"].as_f64().unwrap(), mark);

    let proxied = demo_book(DemoPrices::SpxOnly).await;
    let leg = hedge_leg(&proxied);
    assert_eq!(leg["priced_from"], "SPXW", "{leg}");
    assert!((leg["mark"].as_f64().unwrap() - mark).abs() > 0.01);
    let snapshot = wire(&service::market_snapshot(&proxied).unwrap());
    assert_eq!(snapshot["product_spots"], json!([]));
    assert!(
        snapshot["degraded"]
            .to_string()
            .contains("XSP priced from SPX"),
        "{snapshot}"
    );
}

#[tokio::test]
async fn the_xsp_chain_is_its_own_or_the_spxw_one_marked_so() {
    let body = json!({ "expiry": "2026-12-18", "root": "XSP", "underlying": "XSP" });
    let own = demo_book(DemoPrices::Full).await;
    let listing = expirations(&own, Some("XSP")).await.unwrap();
    assert_eq!(listing["underlying"], "XSP");
    assert_eq!(listing["degraded"], json!([]));
    assert!(listing["expirations"]
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["root"] == "XSP" && e["settlement"] == "pm"));
    let own_chain = chain(&own, body.clone()).await.unwrap();
    assert!(own_chain.get("priced_from").is_none());
    assert_eq!(own_chain["spot"], 775.03);
    assert_eq!(own_chain["root"], "XSP");
    let alias = json!({ "expiry": "2026-12-18", "root": "SPXW", "underlying": "XSP" });
    assert_eq!(chain(&own, alias).await.unwrap(), own_chain);
    let am = json!({ "expiry": "2026-12-18", "root": "SPX", "underlying": "XSP" });
    assert_eq!(
        chain(&own, am).await.unwrap_err().detail,
        "XSP options settle pm, and SPX 2026-12-18 is an AM-settled SPX expiration; ask for SPXW"
    );

    let proxied = demo_book(DemoPrices::SpxOnly).await;
    let listing = expirations(&proxied, Some("XSP")).await.unwrap();
    assert!(
        listing["degraded"]
            .to_string()
            .contains("XSP chain built from SPXW ÷ 10 (fixture"),
        "{}",
        listing["degraded"]
    );
    let monthly = listing["expirations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["expiry"] == "2026-12-18")
        .unwrap();
    assert_eq!(monthly["root"], "XSP");
    assert_eq!(monthly["kind"], "monthly");
    let proxy_chain = chain(&proxied, body).await.unwrap();
    assert_eq!(proxy_chain["priced_from"], "SPXW");
    assert_eq!(proxy_chain["root"], "XSP");
}

#[tokio::test]
async fn an_equity_chain_is_on_its_own_root_and_nothing_elses() {
    let state = demo_book(DemoPrices::Full).await;
    switched(&state, "ACME").await;
    let listing = expirations(&state, None).await.unwrap();
    assert_eq!(listing["underlying"], "ACME");
    let ours = chain(&state, json!({ "expiry": "2026-10-16", "root": "ACME" }))
        .await
        .unwrap();
    assert_eq!(ours["underlying"], "ACME");
    assert_eq!(ours["spot"], 187.5);
    assert_eq!(ours["warnings"], json!([]));

    for underlying in ["XSP", "SPX"] {
        let says = format!("a chain must be on ACME, not {underlying}");
        assert_eq!(
            expirations(&state, Some(underlying))
                .await
                .unwrap_err()
                .detail,
            says
        );
        let body = json!({ "expiry": "2026-10-16", "root": "SPXW", "underlying": underlying });
        let refused = chain(&state, body).await.unwrap_err();
        assert_eq!((refused.slug, refused.detail), ("bad-request", says));
    }
}
