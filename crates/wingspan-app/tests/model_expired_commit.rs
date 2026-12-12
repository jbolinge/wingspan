//! Expired legs on a **model account** (since 0.6.1). Nothing is ever
//! committed for an expired leg on its own: left in the file it is simply
//! valued at its settlement — 0 when it expired worthless, intrinsic against
//! the close recorded for its expiry when it was in the money — and banked in
//! `realized`, exactly as for every other source. Recording that settlement
//! in the file is the trader's explicit Close + Commit: `commit_model` then
//! accepts the expired leg, only to close, dated its expiry, with no fee, at
//! the given price or the settlement the book holds it at
//! (`price_source: "settlement"`).

use std::fs;
use std::path::Path;
use std::sync::Arc;

use chrono::NaiveDate;
use serde_json::{json, Value};
use wingspan_app::config::Config;
use wingspan_app::state::{AppOptions, AppState};
use wingspan_app::{accounts, demo, dto, service};

/// The demo valuation date is Monday 2026-08-31; these legs expired on the
/// Friday before, 2026-08-28, when SPX closed (final, PM) at 7600.
const EXPIRY: &str = "2026-08-28";
const CLOSE: f64 = 7600.0;

/// Trade `Old`, opened 2026-08-20, no fees on the rows so the arithmetic
/// below is the settlement alone:
/// - short 1 SPXW 2026-08-28 P7500 at 4.00 — expired worthless (OTM);
/// - long 1 SPXW 2026-08-28 P7700 at 10.00 — expired 100.00 in the money;
/// - long 1 SPX 2026-10-16 P7400 at 50.00 — live, so the trade stays open.
const BOOK: &str = "\
#,Trade,Leg,Side,Qty,Opened,Open Price,Closed,Close Price,Mark,Status,Fees,Expiry,OCC Symbol,Structure,Key
1,Old,,SELL,1,2026-08-20,4.00,,,,Open,,2026-08-28,SPXW260828P7500,,Old 2026-08-20||2026-08-20 10:00:00
1,Old,,BUY,1,2026-08-20,10.00,,,,Open,,2026-08-28,SPXW260828P7700,,Old 2026-08-20||2026-08-20 10:00:00
1,Old,,BUY,1,2026-08-20,50.00,,,,Open,,2026-10-16,SPX261016P7400,,Old 2026-08-20||2026-08-20 10:00:00
";
const TRADE: &str = "old-2026-08-20";

fn wire<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("every response DTO serialises")
}

fn num(value: &Value) -> f64 {
    value
        .as_f64()
        .unwrap_or_else(|| panic!("a number: {value}"))
}

fn close(a: f64, b: f64, what: &str) {
    assert!(
        (a - b).abs() <= 1e-6 * (1.0 + b.abs()),
        "{what}: {a} vs {b}"
    );
}

/// A model account `Lab` holding [`BOOK`], selected, with the close ledger
/// seeded with the expiry's final print.
async fn lab() -> (Arc<AppState>, std::path::PathBuf) {
    let state_dir = demo::scratch_dir();
    seed_close(&state_dir.join("demo"));
    let mut config: Config = demo::demo_config(state_dir.clone());
    config.trades.root = None;
    let state = AppState::build(
        config,
        AppOptions {
            source_override: None,
            ..demo::demo_options()
        },
    )
    .await
    .expect("the app builds");
    service::create_account(
        &state,
        serde_json::from_value(json!({ "name": "Lab" })).unwrap(),
    )
    .await
    .expect("an account");
    fs::write(accounts::file_path(&state_dir, "lab"), BOOK).unwrap();
    service::reload(&state).await.expect("the book re-reads");
    (state, state_dir)
}

fn seed_close(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    fs::write(
        dir.join("closes.json"),
        json!({ EXPIRY: { "level": CLOSE, "final": true } }).to_string(),
    )
    .unwrap();
}

fn spxw(strike: f64) -> Value {
    json!({
        "underlying": "SPX", "root": "SPXW", "expiry": EXPIRY,
        "settlement": "pm", "strike": strike, "right": "put", "multiplier": 100
    })
}

fn commit(request: Value) -> dto::CommitModelRequest {
    serde_json::from_value(request).expect("a commit request")
}

fn the_trade(state: &AppState) -> Value {
    let trades = wire(&service::trades(state).expect("the open book"));
    trades["trades"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == TRADE)
        .cloned()
        .unwrap_or_else(|| panic!("no {TRADE} in {trades}"))
}

fn warned(trade: &Value, code: &str) -> usize {
    trade["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|w| w["code"] == code)
        .count()
}

/// Short P7500 settles at 0 (+400 banked), long P7700 at 100 (+9000).
const BANKED: f64 = (4.0 - 0.0) * 100.0 + (100.0 - 10.0) * 100.0;

#[tokio::test]
async fn an_expired_leg_left_in_a_model_account_is_valued_at_its_settlement() {
    let (state, state_dir) = lab().await;
    assert_eq!(
        state.valuation_date(),
        NaiveDate::from_ymd_opt(2026, 8, 31).unwrap()
    );
    let source = wire(&service::trade_source(&state));
    assert_eq!(source["account"]["writable"], true, "{source}");

    let row = the_trade(&state);
    // Only the October leg is still a leg; the two expired ones are settled
    // and their result banked.
    assert_eq!(row["legs"].as_array().unwrap().len(), 1, "{row}");
    // …and listed as `expired_legs`, so Close can model their close: the
    // contract, the held quantity, the cost and the settlement the book
    // values them at.
    let expired = row["expired_legs"].as_array().expect("expired_legs");
    let held: Vec<(String, i64, f64, f64)> = expired
        .iter()
        .map(|leg| {
            (
                leg["contract"]["tos_code"].as_str().unwrap().to_owned(),
                leg["qty"].as_i64().unwrap(),
                num(&leg["avg_cost"]),
                num(&leg["settlement"]),
            )
        })
        .collect();
    assert_eq!(
        held,
        vec![
            ("SPXW260828P7500".to_owned(), -1, 4.0, 0.0),
            ("SPXW260828P7700".to_owned(), 1, 10.0, 100.0),
        ],
        "{row}"
    );
    close(num(&row["realized"]), BANKED, "realized");
    // A final PM print: nothing is an estimate, nothing is warned.
    assert_eq!(warned(&row, "expired_leg_unknown_settlement"), 0, "{row}");
    // Nothing was written: the file is exactly what the trader left.
    assert_eq!(
        fs::read_to_string(accounts::file_path(&state_dir, "lab")).unwrap(),
        BOOK
    );
}

#[tokio::test]
async fn close_and_commit_records_the_settlement_dated_the_expiry_without_a_fee() {
    let (state, state_dir) = lab().await;
    let before = the_trade(&state);
    let request = || {
        json!({
            "legs": [
                { "contract": spxw(7500.0), "qty": 1 },
                { "contract": spxw(7700.0), "qty": -1 },
            ],
            "trade_ids": [TRADE],
        })
    };
    let with = |dry_run: bool| {
        let mut body = request();
        body["dry_run"] = json!(dry_run);
        commit(body)
    };

    let dry = wire(
        &service::commit_model(&state, with(true))
            .await
            .expect("a dry run"),
    );
    assert_eq!(dry["committed"], false);
    assert_eq!(dry["legs"][0]["price_source"], "settlement", "{dry}");
    assert_eq!(dry["legs"][1]["price_source"], "settlement", "{dry}");
    let prices: Vec<f64> = dry["legs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| num(&l["price"]))
        .collect();
    assert_eq!(prices, vec![0.0, 100.0], "{dry}");
    assert_eq!(dry["fees"], 0.0);
    assert_eq!(dry["rows_closed"], 2);
    assert_eq!(dry["rows_added"], 0);
    assert_eq!(dry["trade"], Value::Null);
    for line in dry["lines"].as_array().unwrap() {
        assert_eq!(line["action"], "close");
        assert_eq!(line["date"], EXPIRY, "{line}");
        assert_eq!(line["fees"], 0.0);
    }
    // the response's own date is still the valuation date
    assert_eq!(dry["date"], "2026-08-31");
    // buy back the short at 0, sell the long at 100: +10000 to the cash
    assert_eq!(dry["net_cash"], 10_000.0);
    assert_eq!(
        fs::read_to_string(accounts::file_path(&state_dir, "lab")).unwrap(),
        BOOK,
        "a dry run writes nothing"
    );

    let done = wire(
        &service::commit_model(&state, with(false))
            .await
            .expect("a commit"),
    );
    assert_eq!(done["committed"], true);
    // Dry run parity: everything but `committed` is what the preview said.
    let mut same = dry.clone();
    same["committed"] = json!(true);
    assert_eq!(done, same);

    let text = fs::read_to_string(accounts::file_path(&state_dir, "lab")).unwrap();
    assert!(
        text.contains(
            ",SELL,1,2026-08-20,4.00,2026-08-28,0.00,,Closed,0.00,2026-08-28,SPXW260828P7500,"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            ",BUY,1,2026-08-20,10.00,2026-08-28,100.00,,Closed,0.00,2026-08-28,SPXW260828P7700,"
        ),
        "{text}"
    );
    assert!(text.contains(",Open,,2026-10-16,SPX261016P7400,"), "{text}");

    // The book reads the same money back: the settlement was already banked,
    // now it is a recorded close.
    let after = the_trade(&state);
    close(num(&after["realized"]), BANKED, "realized");
    close(
        num(&after["pnl_total"]),
        num(&before["pnl_total"]),
        "pnl_total",
    );
    assert_eq!(after["legs"].as_array().unwrap().len(), 1);
    // Recorded, so nothing is left for Close to offer.
    assert_eq!(after["expired_legs"], json!([]), "{after}");
    assert_eq!(after["status"], "open", "{after}");
}

#[tokio::test]
async fn a_given_price_wins_over_the_settlement_and_mixes_with_live_legs() {
    let (state, state_dir) = lab().await;
    let done = wire(
        &service::commit_model(
            &state,
            commit(json!({
                "legs": [
                    { "contract": spxw(7700.0), "qty": -1, "price": 99.5 },
                    // the live October leg, sold at a typed price: today, with a fee
                    { "contract": {
                        "underlying": "SPX", "root": "SPX", "expiry": "2026-10-16",
                        "settlement": "am", "strike": 7400.0, "right": "put", "multiplier": 100
                      }, "qty": -1, "price": 60.0 },
                ],
                "trade_ids": [TRADE], "dry_run": false
            })),
        )
        .await
        .expect("a commit"),
    );
    assert_eq!(done["legs"][0]["price_source"], "given");
    assert_eq!(done["legs"][1]["price_source"], "given");
    let line = |code: &str| {
        done["lines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["tos_code"] == code)
            .cloned()
            .unwrap()
    };
    let expired = line("SPXW260828P7700");
    assert_eq!(
        (expired["date"].clone(), expired["fees"].clone()),
        (json!(EXPIRY), json!(0.0))
    );
    let live = line("SPX261016P7400");
    assert_eq!(
        (live["date"].clone(), live["fees"].clone()),
        (json!("2026-08-31"), json!(1.26))
    );
    assert_eq!(done["fees"], 1.26);

    let text = fs::read_to_string(accounts::file_path(&state_dir, "lab")).unwrap();
    assert!(text.contains(",2026-08-28,99.50,,Closed,0.00,"), "{text}");
    assert!(text.contains(",2026-08-31,60.00,,Closed,1.26,"), "{text}");
    // the short P7500 is untouched: still open in the file, still settled at 0
    assert!(text.contains(",SELL,1,2026-08-20,4.00,,,,Open,,"), "{text}");
}

#[tokio::test]
async fn an_expired_leg_may_only_close() {
    let (state, state_dir) = lab().await;
    let refused = |legs: Value, trade_ids: Value, name: Value| {
        let state = Arc::clone(&state);
        async move {
            service::commit_model(
                &state,
                commit(json!({
                    "legs": legs, "trade_ids": trade_ids, "new_trade_name": name, "dry_run": true
                })),
            )
            .await
            .expect_err("refused")
        }
    };
    // More than the trade holds open.
    let err = refused(
        json!([{ "contract": spxw(7500.0), "qty": 2 }]),
        json!([TRADE]),
        Value::Null,
    )
    .await;
    assert_eq!((err.status(), err.slug), (422, "invalid-commit"), "{err:?}");
    assert!(
        err.detail.contains("SPXW260828P7500") && err.detail.contains("expired on 2026-08-28"),
        "{}",
        err.detail
    );
    // The same direction as held: nothing to close, all of it would open.
    let err = refused(
        json!([{ "contract": spxw(7500.0), "qty": -1 }]),
        json!([TRADE]),
        Value::Null,
    )
    .await;
    assert_eq!(err.slug, "invalid-commit");
    // A new trade of an expired contract: never.
    let err = refused(
        json!([{ "contract": spxw(7600.0), "qty": 1, "price": 0.0 }]),
        json!([]),
        json!("New"),
    )
    .await;
    assert_eq!(err.slug, "invalid-commit", "{err:?}");
    assert!(err.detail.contains("SPXW260828P7600"), "{}", err.detail);
    assert_eq!(
        fs::read_to_string(accounts::file_path(&state_dir, "lab")).unwrap(),
        BOOK
    );

    // Every command that prices a model leg still refuses an expired one.
    let graph: dto::RiskGraphRequest = serde_json::from_value(json!({
        "trade_ids": [], "points": 3,
        "model_legs": [{ "contract": spxw(7500.0), "qty": 1 }]
    }))
    .unwrap();
    assert_eq!(
        service::risk_graph(&state, graph).unwrap_err().slug,
        "out-of-range"
    );
    let orders: dto::ModelOrdersRequest = serde_json::from_value(json!({
        "model_legs": [{ "contract": spxw(7500.0), "qty": 1 }]
    }))
    .unwrap();
    assert_eq!(
        service::model_orders(&state, &orders).unwrap_err().slug,
        "out-of-range"
    );
}
