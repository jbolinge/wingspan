//! Units of the underlying (shares, index units) through the service layer:
//! modeled, priced, committed into an account file, read back and held — and
//! the Model tab's underlying row (`underlying_stats`).
//!
//! The demo market prices SPX at 7750, XSP at 775.03 (not SPX ÷ 10) and the
//! made-up stock ACME at 187.50.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};
use wingspan_app::error::ApiError;
use wingspan_app::source::SourceRef;
use wingspan_app::state::{AppOptions, AppState};
use wingspan_app::{accounts, demo, dto, service};
use wingspan_marketdata::testing::thetadata::{FakeTerminalConfig, FakeThetaTerminal, IndicesTier};

// ------------------------------------------------------------------ helpers

fn wire<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("every response DTO serialises")
}

fn num(value: &Value) -> f64 {
    value
        .as_f64()
        .unwrap_or_else(|| panic!("a number: {value}"))
}

fn close(a: f64, b: f64, what: &str) {
    assert!((a - b).abs() < 1e-6 * (1.0 + b.abs()), "{what}: {a} vs {b}");
}

async fn switch(state: &AppState, symbol: &str) {
    let request = dto::SetUnderlyingRequest {
        symbol: symbol.to_string(),
    };
    service::set_underlying(state, request)
        .await
        .expect("a switch");
}

/// The bundled demo book.
async fn demo_book() -> Arc<AppState> {
    let mut options = demo::demo_options();
    options.source_override = Some(SourceRef::Csv {
        path: demo::demo_book_root().join("legs.csv"),
    });
    AppState::build(demo::demo_config(demo::scratch_dir()), options)
        .await
        .expect("the demo book builds")
}

/// An empty model account `Lab` with a half-cent share fee, and its file.
async fn lab() -> (Arc<AppState>, PathBuf) {
    let dir = demo::scratch_dir();
    let mut config = demo::demo_config(dir.clone());
    config.trades.root = None;
    let options = AppOptions {
        source_override: None,
        ..demo::demo_options()
    };
    let state = AppState::build(config, options).await.expect("the app");
    let create = json!({ "name": "Lab", "fee_per_share": 0.005 });
    let created = service::create_account(&state, serde_json::from_value(create).unwrap())
        .await
        .expect("an account");
    assert_eq!(wire(&created)["account"]["fees"]["fee_per_share"], 0.005);
    (state, accounts::file_path(&dir, "lab"))
}

fn option(underlying: &str, strike: f64, right: &str) -> Value {
    let (root, settlement) = match underlying {
        "SPX" => ("SPX", "am"),
        other => (other, "pm"),
    };
    json!({
        "underlying": underlying, "root": root, "expiry": "2026-10-16",
        "settlement": settlement, "strike": strike, "right": right, "multiplier": 100
    })
}

fn units(entries: &[(&str, i32)]) -> Value {
    entries
        .iter()
        .map(|(underlying, qty)| json!({ "underlying": underlying, "qty": qty }))
        .collect()
}

fn graph(state: &AppState, request: Value) -> Result<Value, ApiError> {
    service::risk_graph(state, serde_json::from_value(request).unwrap()).map(|r| wire(&r))
}

fn portfolio(state: &AppState, request: Value) -> Result<Value, ApiError> {
    service::portfolio_for(state, &serde_json::from_value(request).unwrap()).map(|r| wire(&r))
}

fn orders(state: &AppState, request: Value) -> Result<Value, ApiError> {
    service::model_orders(state, &serde_json::from_value(request).unwrap()).map(|r| wire(&r))
}

fn what_if(state: &AppState, request: Value) -> Result<Value, ApiError> {
    service::what_if(state, serde_json::from_value(request).unwrap()).map(|r| wire(&r))
}

async fn commit(state: &AppState, request: Value) -> Result<Value, ApiError> {
    service::commit_model(state, serde_json::from_value(request).unwrap())
        .await
        .map(|r| wire(&r))
}

async fn stats(state: &AppState, underlying: Option<&str>) -> Result<Value, ApiError> {
    let request = dto::UnderlyingStatsRequest {
        underlying: underlying.map(str::to_string),
    };
    service::underlying_stats(state, request)
        .await
        .map(|r| wire(&r))
}

fn trades(state: &AppState) -> Vec<Value> {
    wire(&service::trades(state).unwrap())["trades"]
        .as_array()
        .unwrap()
        .clone()
}

/// The value of `line` at the exact node `spot`.
fn at_spot(graph: &Value, line: &str) -> f64 {
    let spot = num(&graph["spot"]);
    let at = graph["prices"]
        .as_array()
        .unwrap()
        .iter()
        .position(|p| num(p) == spot)
        .expect("spot is a node");
    let line = graph["lines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["key"] == line)
        .unwrap_or_else(|| panic!("no {line} line"));
    num(&line["pnl"][at])
}

// ----------------------------------------------------------------- modeled

#[test]
fn a_request_without_the_new_fields_is_the_request_it_was() {
    let graph: dto::RiskGraphRequest = serde_json::from_value(json!({})).unwrap();
    assert!(graph.model_units.is_empty());
    assert!(wire(&graph).get("model_units").is_none());
    let what_if: dto::WhatIfRequest = serde_json::from_value(json!({
        "trade_ids": [], "price": 7000.0, "date": "2026-09-18"
    }))
    .unwrap();
    assert!(what_if.model_units.is_empty());
    let portfolio: dto::PortfolioRequest = serde_json::from_value(json!({})).unwrap();
    assert!(portfolio.model_units.is_empty());
    let orders: dto::ModelOrdersRequest = serde_json::from_value(json!({})).unwrap();
    assert!(orders.model_units.is_empty());
    let commit: dto::CommitModelRequest =
        serde_json::from_value(json!({ "legs": [], "dry_run": true })).unwrap();
    assert!(commit.units.is_empty());
    // A fractional or an unnamed unit never reaches the service.
    for unit in [
        json!({ "underlying": "ACME", "qty": 1.5 }),
        json!({ "qty": 1 }),
    ] {
        assert!(serde_json::from_value::<dto::ModelUnitDto>(unit).is_err());
    }
}

/// Nothing about units shows on a book that holds none.
#[tokio::test]
async fn the_new_response_fields_are_omitted_when_empty() {
    let state = demo_book().await;
    for trade in trades(&state) {
        assert!(trade.get("units").is_none(), "{trade}");
    }
    let answer = orders(
        &state,
        json!({ "model_legs": [{ "contract": option("SPX", 7500.0, "put"), "qty": 1 }] }),
    )
    .unwrap();
    assert!(answer.get("stock_orders").is_none(), "{answer}");
    assert!(answer.get("notes").is_none(), "{answer}");
}

#[tokio::test]
async fn units_alone_are_a_straight_line_through_zero_at_spot() {
    let state = demo_book().await;
    let model = units(&[("SPX", 2), ("SPX", 3)]);
    let drawn = graph(&state, json!({ "trade_ids": [], "model_units": model })).unwrap();
    let lines = drawn["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 1, "only T+0");
    close(at_spot(&drawn, "t0"), 0.0, "worth nothing at spot");
    let spot = num(&drawn["spot"]);
    for (price, pnl) in drawn["prices"]
        .as_array()
        .unwrap()
        .iter()
        .zip(lines[0]["pnl"].as_array().unwrap())
    {
        close(num(pnl), 5.0 * (num(price) - spot), "five dollars a point");
    }
    for field in ["front_expiry", "terminal", "pop", "front_atm_iv"] {
        assert_eq!(drawn[field], Value::Null, "{field}");
    }
    assert_eq!(drawn["sigma_bands"]["one"], json!([spot, spot]));
    assert!(num(&drawn["max_profit_on_range"]) > 0.0);
    assert!(num(&drawn["max_loss_on_range"]) < 0.0);
    assert_eq!(drawn["per_trade"][0]["trade_id"], "model");

    let priced = what_if(
        &state,
        json!({ "trade_ids": [], "price": spot + 10.0, "date": "2026-12-01", "model_units": model }),
    )
    .unwrap();
    close(num(&priced["pnl"]), 50.0, "what-if");
    close(num(&priced["greeks"]["delta"]), 5.0, "what-if delta");

    let header = portfolio(&state, json!({ "ids": [], "model_units": model })).unwrap();
    assert_eq!(header["count"], 0);
    assert_eq!(header["pnl_total"], 0.0);
    close(num(&header["greeks"]["delta"]), 5.0, "delta");
    for greek in ["gamma", "theta", "vega"] {
        assert_eq!(header["greeks"][greek], 0.0, "{greek}");
    }
    assert_eq!(header["weighted_vega"], 0.0);

    // Cancelled out they are no model: the whole book again.
    let nothing = units(&[("SPX", 2), ("SPX", -2)]);
    assert_eq!(
        graph(&state, json!({ "model_units": nothing })).unwrap(),
        graph(&state, json!({})).unwrap()
    );
}

/// An XSP unit beside SPX legs: a tenth of a point of delta, entered at XSP's
/// own level, so the graph still meets zero at spot.
#[tokio::test]
async fn an_xsp_unit_beside_spx_legs_has_a_tenth_of_the_delta() {
    let state = demo_book().await;
    let legs = json!([{ "contract": option("SPX", 7500.0, "put"), "qty": 1 }]);
    let without = portfolio(&state, json!({ "model_legs": legs })).unwrap();
    let with = portfolio(
        &state,
        json!({ "model_legs": legs, "model_units": units(&[("XSP", 1)]) }),
    )
    .unwrap();
    close(
        num(&with["greeks"]["delta"]) - num(&without["greeks"]["delta"]),
        0.1,
        "one XSP unit",
    );
    for same in ["weighted_vega", "weighted_vega_reference", "greeks_source"] {
        assert_eq!(with[same], without[same], "{same}");
    }
    let drawn = graph(
        &state,
        json!({ "model_legs": legs, "model_units": units(&[("XSP", 10)]) }),
    )
    .unwrap();
    close(at_spot(&drawn, "t0"), 0.0, "t0 at spot");
}

#[tokio::test]
async fn a_unit_the_model_cannot_hold_is_refused_with_its_sentence() {
    let state = demo_book().await;
    let refused = |model: Value| {
        let err = graph(&state, json!({ "model_units": model })).expect_err("refused");
        for other in [
            portfolio(&state, json!({ "model_units": model })),
            orders(&state, json!({ "model_units": model })),
            what_if(
                &state,
                json!({ "trade_ids": [], "price": 7000.0, "date": "2026-09-18", "model_units": model }),
            ),
        ] {
            assert_eq!(other.unwrap_err().detail, err.detail);
        }
        (err.status(), err.slug, err.detail)
    };
    let sentence = |qty: i64, noun: &str| {
        format!(
            "a modeled quantity of {qty} is not a whole number of {noun} between 1 and 100000 \
             either way"
        )
    };
    for qty in [0, 100_001, -100_001] {
        assert_eq!(
            refused(units(&[("SPX", qty)])),
            (422, "out-of-range", sentence(qty.into(), "units"))
        );
    }
    assert_eq!(
        refused(units(&[("SPX", 1); 65])),
        (
            422,
            "out-of-range",
            "65 modeled units is more than the 64 a model holds".to_string()
        )
    );
    for symbol in ["AAPL", "SPXW"] {
        assert_eq!(
            refused(units(&[(symbol, 1)])),
            (
                400,
                "bad-request",
                format!("a modeled unit must be on SPX or XSP, not {symbol}")
            )
        );
    }
    assert!(graph(
        &state,
        json!({ "model_units": units(&[("SPX", -100_000)]) })
    )
    .is_ok());

    switch(&state, "ACME").await;
    let err = graph(&state, json!({ "model_units": units(&[("ACME", 0)]) })).unwrap_err();
    assert_eq!(err.detail, sentence(0, "shares"));
}

#[tokio::test]
async fn shares_are_an_order_line_and_index_units_are_a_note() {
    let state = demo_book().await;
    let legs = json!([{ "contract": option("SPX", 7500.0, "put"), "qty": 1 }]);
    let both = orders(
        &state,
        json!({ "model_legs": legs, "model_units": units(&[("SPX", 5), ("XSP", -3)]) }),
    )
    .unwrap();
    assert_eq!(
        both["notes"],
        json!([
            "SPX units are not tradable: no order line for +5 SPX.",
            "XSP units are not tradable: no order line for -3 XSP."
        ])
    );
    assert!(both.get("stock_orders").is_none(), "{both}");
    let line = both["orders"][0]["line"].as_str().unwrap();
    assert_eq!(both["text"], format!("{line}\n"), "a note is never copied");

    switch(&state, "ACME").await;
    let covered = orders(
        &state,
        json!({
            "model_legs": [{ "contract": option("ACME", 200.0, "call"), "qty": -1 }],
            "model_units": units(&[("ACME", 100)]),
        }),
    )
    .unwrap();
    assert_eq!(
        covered["stock_orders"],
        json!([{
            "side": "buy", "qty": 100, "symbol": "ACME", "price": 187.5,
            "line": "BUY +100 ACME @187.50 LMT"
        }])
    );
    let call = covered["orders"][0]["line"].as_str().unwrap();
    assert_eq!(
        covered["text"],
        format!("{call}\nBUY +100 ACME @187.50 LMT\n")
    );
    let short = orders(&state, json!({ "model_units": units(&[("ACME", -7)]) })).unwrap();
    assert_eq!(short["text"], "SELL -7 ACME @187.50 LMT\n");
    assert_eq!(short["orders"], json!([]));
}

// --------------------------------------------------------------- committed

/// Open shares, sell a call against them, close part, then flip through zero:
/// each read back from the file.
#[tokio::test]
async fn shares_commit_reload_and_flip() {
    let (state, file) = lab().await;
    switch(&state, "ACME").await;

    let buy = json!([{ "underlying": "ACME", "qty": 100 }]);
    let preview = commit(
        &state,
        json!({ "legs": [], "units": buy, "new_trade_name": "Covered", "dry_run": true }),
    )
    .await
    .unwrap();
    assert_eq!(preview["committed"], false);
    assert_eq!(preview["legs"], json!([]));
    assert_eq!(
        preview["units"],
        json!([{ "underlying": "ACME", "qty": 100, "price": 187.5, "price_source": "mark" }])
    );
    assert!(trades(&state).is_empty());

    let opened = commit(
        &state,
        json!({ "legs": [], "units": buy, "new_trade_name": "Covered", "dry_run": false }),
    )
    .await
    .unwrap();
    assert_eq!(opened["lines"][0]["tos_code"], "ACME");
    // 100 × half a cent, and no ×100 on the money.
    assert_eq!(opened["fees"], 0.5);
    assert_eq!(opened["net_cash"], -18_750.5);
    let id = opened["trade"]["id"].as_str().unwrap().to_string();
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(
        text.contains(",BUY,100,2026-08-31,187.5"),
        "a plain Legs row: {text}"
    );
    assert!(text.contains(",ACME,"), "{text}");

    let held = trades(&state);
    assert_eq!(held.len(), 1);
    assert_eq!(held[0]["dte"], Value::Null);
    assert_eq!(held[0]["legs"], json!([]));
    assert_eq!(held[0]["staleness_secs"], Value::Null);
    assert_eq!(held[0]["staleness_partial"], false);
    assert_eq!(held[0]["structure"], "100x ACME shares");
    assert_eq!(
        held[0]["units"],
        json!([{
            "underlying": "ACME", "qty": 100, "avg_cost": 187.5, "mark": 187.5,
            "greeks": { "delta": 1.0, "gamma": 0.0, "theta": 0.0, "vega": 0.0 }
        }])
    );
    assert_eq!(held[0]["greeks"]["delta"], 100.0);
    close(num(&held[0]["pnl_total"]), -0.5, "the fee");
    let drawn = graph(&state, json!({ "trade_ids": [id] })).unwrap();
    close(
        at_spot(&drawn, "t0"),
        num(&held[0]["pnl_total"]),
        "t0 at spot is pnl_total",
    );

    // A call against them.
    let sold = commit(
        &state,
        json!({
            "legs": [{ "contract": option("ACME", 200.0, "call"), "qty": -1, "price": 4.2 }],
            "trade_ids": [id], "dry_run": false
        }),
    )
    .await
    .unwrap();
    assert!(sold.get("units").is_none(), "{sold}");
    let held = trades(&state);
    assert_eq!(held[0]["units"][0]["qty"], 100);
    assert_eq!(held[0]["legs"].as_array().unwrap().len(), 1);
    assert_eq!(held[0]["dte"], 46);
    let drawn = graph(&state, json!({ "trade_ids": [id] })).unwrap();
    close(
        at_spot(&drawn, "t0"),
        num(&held[0]["pnl_total"]),
        "covered call: t0 at spot is pnl_total",
    );
    assert_eq!(drawn["terminal"]["date"], "2026-10-16");

    // Part of the shares, at a price given.
    let part = commit(
        &state,
        json!({
            "legs": [], "units": [{ "underlying": "ACME", "qty": -30, "price": 190.0 }],
            "trade_ids": [id], "dry_run": false
        }),
    )
    .await
    .unwrap();
    assert_eq!(part["units"][0]["price_source"], "given");
    assert_eq!(
        (&part["rows_split"], &part["rows_added"]),
        (&json!(1), &json!(0))
    );
    assert_eq!(part["fees"], 0.15);
    assert_eq!(trades(&state)[0]["units"][0]["qty"], 70);

    // More than is held: closed, and the rest opened short.
    let flip = commit(
        &state,
        json!({
            "legs": [], "units": [{ "underlying": "ACME", "qty": -100, "price": 191.0 }],
            "trade_ids": [id], "dry_run": false
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        (&flip["rows_closed"], &flip["rows_added"]),
        (&json!(1), &json!(1))
    );
    let held = trades(&state);
    assert_eq!(held[0]["units"][0]["qty"], -30);
    assert_eq!(held[0]["units"][0]["avg_cost"], 191.0);
    close(
        num(&held[0]["realized"]),
        30.0 * 2.5 + 70.0 * 3.5,
        "30 at 190 and 70 at 191, bought at 187.50",
    );

    // All of it closed: banked, with nothing held.
    let done = commit(
        &state,
        json!({
            "legs": [{ "contract": option("ACME", 200.0, "call"), "qty": 1, "price": 1.0 }],
            "units": [{ "underlying": "ACME", "qty": 30, "price": 189.0 }],
            "trade_ids": [id], "dry_run": false
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        (&done["trades_open"], &done["trades_closed"]),
        (&json!(0), &json!(1))
    );
    assert!(trades(&state).is_empty());
    let closed = wire(&service::trades_closed(&state).unwrap());
    assert!(closed["trades"][0].get("units").is_none(), "{closed}");
    close(
        num(&closed["trades"][0]["realized"]),
        320.0 + 60.0 + 320.0,
        "shares, the short 30, the call",
    );
}

#[tokio::test]
async fn index_units_commit_free_and_xsp_joins_an_spx_trade() {
    let (state, _) = lab().await;
    let done = commit(
        &state,
        json!({
            "legs": [{ "contract": option("SPX", 7500.0, "put"), "qty": 1, "price": 60.0 }],
            "units": [{ "underlying": "XSP", "qty": 10 }, { "underlying": "SPX", "qty": -2 }],
            "new_trade_name": "Hedge", "dry_run": false
        }),
    )
    .await
    .unwrap();
    assert_eq!(done["fees"], 1.26, "the option's alone");
    // SPX ÷ 10: nothing on XSP is quoted yet, so the snapshot has no level.
    let prices: Vec<(&Value, &Value)> = done["units"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| (&u["underlying"], &u["price"]))
        .collect();
    assert_eq!(
        prices,
        [
            (&json!("SPX"), &json!(7750.0)),
            (&json!("XSP"), &json!(775.0))
        ]
    );
    let held = &trades(&state)[0];
    assert_eq!(held["units"][0]["underlying"], "SPX");
    assert_eq!(held["units"][1]["greeks"]["delta"], 0.1);
    close(
        num(&held["greeks"]["delta"]),
        100.0 * num(&held["legs"][0]["greeks"]["delta"]) - 2.0 + 1.0,
        "the put, -2 SPX, 10 XSP",
    );

    // An XSP option in the book brings XSP's own level with it, and the units
    // take it: 775.03, not a tenth of 7750.
    let id = &done["trade"]["id"];
    let put = json!([{ "contract": option("XSP", 750.0, "put"), "qty": 1, "price": 6.0 }]);
    let add = json!({ "legs": put, "trade_ids": [id], "dry_run": false });
    commit(&state, add).await.unwrap();
    state.market.refresh_once().await.unwrap();
    let held = &trades(&state)[0];
    assert_eq!(held["units"][1]["mark"], 775.03);
    let drawn = graph(&state, json!({ "trade_ids": [id] })).unwrap();
    close(
        at_spot(&drawn, "t0"),
        num(&held["pnl_total"]),
        "t0 at spot is pnl_total",
    );
}

#[tokio::test]
async fn a_unit_commit_is_refused_like_a_legs() {
    let (state, file) = lab().await;
    let before = std::fs::read_to_string(&file).unwrap();
    let refused = |units: Value| {
        let request = json!({
            "legs": [], "units": units, "new_trade_name": "T", "dry_run": false
        });
        let state = Arc::clone(&state);
        async move {
            let err = commit(&state, request).await.expect_err("refused");
            (err.slug, err.detail)
        }
    };
    let (slug, detail) = refused(json!([])).await;
    assert_eq!(slug, "invalid-commit");
    assert_eq!(detail, "nothing to commit: the legs net to nothing");
    let (slug, detail) = refused(units(&[("SPX", 1), ("SPX", -1)])).await;
    assert_eq!(slug, "invalid-commit");
    assert_eq!(
        detail,
        "nothing to commit: the legs and units net to nothing"
    );
    let (slug, detail) = refused(json!([
        { "underlying": "SPX", "qty": 1, "price": 7000.0 },
        { "underlying": "SPX", "qty": 1, "price": 7001.0 }
    ]))
    .await;
    assert_eq!(slug, "invalid-commit");
    assert_eq!(detail, "SPX has two different prices; give it one");
    for price in [-1.0, 100_001.0, 1.23456] {
        let (slug, _) = refused(json!([{ "underlying": "SPX", "qty": 1, "price": price }])).await;
        assert_eq!(slug, "out-of-range", "{price}");
    }
    assert_eq!(refused(units(&[("ACME", 1)])).await.0, "bad-request");
    assert_eq!(refused(units(&[("SPX", 0)])).await.0, "out-of-range");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
}

#[tokio::test]
async fn a_past_commit_books_the_level_of_that_instant() {
    let (state, _) = lab().await;
    let live = num(&wire(&service::market_snapshot(&state).unwrap())["spot"]["last"]);
    let request = json!({ "date": "2026-08-20", "time": "10:00" });
    service::set_time_travel(&state, serde_json::from_value(request).unwrap())
        .await
        .expect("the demo has history");
    let then = num(&wire(&service::market_snapshot(&state).unwrap())["spot"]["last"]);
    assert_ne!(then, live);
    let done = commit(
        &state,
        json!({
            "legs": [], "units": units(&[("SPX", 5)]), "new_trade_name": "Past", "dry_run": false
        }),
    )
    .await
    .unwrap();
    assert_eq!(done["date"], "2026-08-20");
    assert_eq!(done["units"][0]["price"], then);
    assert_eq!(trades(&state)[0]["units"][0]["mark"], then);

    // Back at Live it is held at a profit or a loss of five points a point.
    let live_again = serde_json::from_value(json!({ "live": true })).unwrap();
    service::set_time_travel(&state, live_again).await.unwrap();
    close(
        num(&trades(&state)[0]["pnl_open"]),
        5.0 * (live - then),
        "carried to today",
    );
}

/// Settling an expired leg into a position's cash leaves its units alone.
#[tokio::test]
async fn a_covered_call_whose_call_expired_still_draws_its_shares() {
    let dir = demo::scratch_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let csv = dir.join("covered.csv");
    std::fs::write(
        &csv,
        format!(
            "{}\n\
             1,Covered,,BUY,100,2026-08-03,180.00,,,,Open,0.00,,ACME,,Covered 2026-08-03||2026-08-03 10:00:00\n\
             1,Covered,,SELL,1,2026-08-03,2.00,,,,Open,0.65,2026-08-21,ACME260821C300,,Covered 2026-08-03||2026-08-03 10:00:00\n",
            wingspan_core::commit::CANONICAL_HEADER
        ),
    )
    .unwrap();
    let mut options = demo::demo_options();
    options.source_override = Some(SourceRef::Csv { path: csv });
    let state = AppState::build(demo::demo_config(dir), options)
        .await
        .unwrap();
    switch(&state, "ACME").await;
    let held = trades(&state);
    assert_eq!(held.len(), 1, "open on its shares");
    assert_eq!(held[0]["expired_legs"].as_array().unwrap().len(), 1);
    assert_eq!(held[0]["units"][0]["qty"], 100);

    let book = state.book();
    let priced = state.priced().unwrap();
    let settled =
        book.with_settlements(book.open_positions(), &priced.marks(demo::valuation_date()));
    assert_eq!(settled[0].units, book.open_positions()[0].units);
    assert_eq!(settled[0].units.len(), 1);
    let drawn = graph(&state, json!({})).unwrap();
    close(
        at_spot(&drawn, "t0"),
        num(&held[0]["pnl_total"]),
        "t0 at spot is pnl_total",
    );
}

// ---------------------------------------------------------------- accounts

#[tokio::test]
async fn the_share_fee_is_validated_kept_and_absent_from_an_old_registry() {
    let dir = demo::scratch_dir();
    std::fs::create_dir_all(accounts::dir(&dir)).unwrap();
    std::fs::write(
        accounts::registry_path(&dir),
        json!({ "version": 1, "accounts": [{
            "id": "old", "name": "Old", "created_at": "2026-08-01T00:00:00Z",
            "fee_per_contract": "1.26", "fee_per_contract_xsp": "0.70"
        }] })
        .to_string(),
    )
    .unwrap();
    let account = accounts::read(&dir).unwrap().accounts[0].clone();
    assert!(account.fee_per_share.is_zero());

    let (state, _) = lab().await;
    let update = |body: Value| {
        service::update_account(&state, serde_json::from_value(body).unwrap()).map(|a| wire(&a))
    };
    for fee in [-0.01, 1.01, 0.000_01] {
        let err = update(json!({ "id": "lab", "fee_per_share": fee })).unwrap_err();
        assert_eq!(err.slug, "out-of-range", "{fee}");
        assert!(err.detail.starts_with("fee_per_share "), "{}", err.detail);
    }
    let kept = update(json!({ "id": "lab", "name": "Lab II" })).unwrap();
    assert_eq!(kept["fees"]["fee_per_share"], 0.005);
    let changed = update(json!({ "id": "lab", "fee_per_share": 0.0035 })).unwrap();
    assert_eq!(changed["fees"]["fee_per_share"], 0.0035);
    assert_eq!(changed["fees"]["fee_per_contract"], 1.26);
    assert_eq!(
        wire(&service::accounts(&state))["default_fees"]["fee_per_share"],
        0.0
    );
}

// -------------------------------------------------------- underlying stats

#[tokio::test]
async fn the_underlying_row_has_a_range_and_a_thirty_day_vol() {
    let state = demo_book().await;
    for product in [None, Some("XSP")] {
        let row = stats(&state, product).await.unwrap();
        assert_eq!(row["underlying"], product.unwrap_or("SPX"));
        assert_eq!(row["session"], "2026-08-31");
        let last = if product.is_some() { 775.03 } else { 7750.0 };
        assert!(num(&row["low"]) < last && last < num(&row["high"]), "{row}");
        assert!(num(&row["low"]) <= num(&row["open"]), "{row}");
        assert!((0.05..0.6).contains(&num(&row["iv"])), "{row}");
        assert_eq!(row["iv_days"], 30);
        assert_eq!(row["iv_source"], "fixture");
        let expiries = row["iv_expiries"].as_array().unwrap();
        assert!((1..=2).contains(&expiries.len()), "{row}");
    }
    let err = stats(&state, Some("ACME")).await.unwrap_err();
    assert_eq!((err.status(), err.slug), (400, "bad-request"));
    assert_eq!(err.detail, "a quote must be on SPX or XSP, not ACME");

    switch(&state, "ACME").await;
    let row = stats(&state, None).await.unwrap();
    assert_eq!(row["underlying"], "ACME");
    assert!(num(&row["low"]) < 187.5 && 187.5 < num(&row["high"]));
}

/// Today's high would be hindsight; the vol of that instant is not.
#[tokio::test]
async fn under_time_travel_the_range_is_null_and_the_vol_is_not() {
    let state = demo_book().await;
    let request = json!({ "date": "2026-08-25", "time": "11:00" });
    service::set_time_travel(&state, serde_json::from_value(request).unwrap())
        .await
        .unwrap();
    let row = stats(&state, None).await.unwrap();
    for field in ["open", "high", "low", "session"] {
        assert_eq!(row[field], Value::Null, "{field}");
    }
    assert!(num(&row["iv"]) > 0.0, "{row}");
    assert_eq!(row["as_of"], wire(&state.snapshot().unwrap().as_of));
}

/// An ordinary run on the fake terminal at `base_url`.
async fn ordinary(base_url: &str, dir: &Path) -> Arc<AppState> {
    let mut config = demo::demo_config(dir.to_path_buf());
    config.thetadata.enabled = true;
    config.thetadata.base_url = base_url.to_string();
    config.yfinance.enabled = false;
    AppState::build(
        config,
        AppOptions {
            valuation_date: Some(demo::valuation_date()),
            clock: demo::clock(),
            source_override: Some(SourceRef::Csv {
                path: demo::demo_book_root().join("legs.csv"),
            }),
            ..AppOptions::default()
        },
    )
    .await
    .expect("the app builds")
}

/// Whatever is missing is a dash: a plan with no index bars costs the range
/// only, and a market served from the disk cache — no range, no chain — both.
#[tokio::test]
async fn what_no_provider_has_is_null_and_never_an_error() {
    let dir = demo::scratch_dir();
    {
        let fake = FakeThetaTerminal::start().await;
        let state = ordinary(&fake.base_url(), &dir).await;
        let row = stats(&state, None).await.unwrap();
        assert!(num(&row["high"]) >= 7750.0, "{row}");
        assert_eq!(row["iv_source"], "thetadata");
    }
    {
        // No index prices on this plan: the spot is the cache's.
        let fake = FakeThetaTerminal::start_with(FakeTerminalConfig {
            indices_tier: IndicesTier::Value,
            ..FakeTerminalConfig::default()
        })
        .await;
        let state = ordinary(&fake.base_url(), &dir).await;
        assert_eq!(state.snapshot().unwrap().spot_source, "cache");
        let row = stats(&state, None).await.unwrap();
        for field in ["open", "high", "low", "session"] {
            assert_eq!(row[field], Value::Null, "{field}: {row}");
        }
        assert!(num(&row["iv"]) > 0.0, "{row}");
        assert_eq!(row["iv_source"], "thetadata");
    }
    // Nothing listens on the discard port.
    let state = ordinary("http://127.0.0.1:9", &dir).await;
    let degraded = state.snapshot().unwrap().degraded.clone();
    let row = stats(&state, None).await.unwrap();
    for field in ["open", "high", "low", "session", "iv", "iv_source"] {
        assert_eq!(row[field], Value::Null, "{field}: {row}");
    }
    assert_eq!(row["iv_expiries"], json!([]));
    assert_eq!(row["iv_days"], 30);
    assert_eq!(state.snapshot().unwrap().degraded, degraded);

    // No snapshot at all is the one 503.
    let state = ordinary("http://127.0.0.1:9", &demo::scratch_dir()).await;
    assert!(state.snapshot().is_none());
    let err = stats(&state, None).await.unwrap_err();
    assert_eq!((err.status(), err.slug), (503, "no-market-data"));
}
