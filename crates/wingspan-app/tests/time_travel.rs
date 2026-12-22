//! Time travel, end to end at the service level (since 0.7.0): pick a past
//! instant and treat it as "now" everywhere — the book as it stood then, the
//! market as it was then, DTE/DIT from that day, commits dated then — and
//! come back to Live with nothing persisted.
//!
//! The demo wiring is the only one with a history provider (the synthetic
//! fixture, anchored at the present), so these tests run on it. The book is
//! the bundled synthetic one (`fixtures/demo/legs.csv`), valued at the demo
//! present, Monday 2026-08-31 12:00 New York:
//!
//! * Sep Put Spread — opened 08-10, closed 08-21 (a date-only close);
//! * Oct Strangle — opened 08-24 at 10:12:35 **Chicago** (11:12:35 New York);
//! * Nov Condor, XSP Hedge — opened 08-26.
//!
//! The user's own words are the spec of the visibility tests: a trade placed
//! on a day does not exist the day before, and a position whose legs have all
//! expired leaves Open positions the day after.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};
use chrono_tz::America::New_York;
use serde_json::{json, Value};
use wingspan_app::config::Config;
use wingspan_app::error::ApiError;
use wingspan_app::state::{AppOptions, AppState, ServerEvent, TradesChangedReason};
use wingspan_app::{accounts, demo, dto, service};
use wingspan_core::contract::OptionContract;
use wingspan_marketdata::{FixtureConfig, FixtureSource};

// ------------------------------------------------------------------ helpers

fn wire<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("every response DTO serialises")
}

/// A New York wall-clock instant.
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

/// The demo present: Monday 2026-08-31 12:00 New York.
fn present() -> DateTime<Utc> {
    ny(2026, 8, 31, 12, 0)
}

/// The bundled synthetic book on the demo wiring, in its own scratch dir.
async fn demo_book_in(state_dir: &Path) -> Arc<AppState> {
    let mut options = demo::demo_options();
    options.source_override = Some(wingspan_app::source::SourceRef::Csv {
        path: demo::demo_book_root().join("legs.csv"),
    });
    AppState::build(demo::demo_config(state_dir.to_path_buf()), options)
        .await
        .expect("the demo book builds")
}

async fn demo_book() -> Arc<AppState> {
    demo_book_in(&demo::scratch_dir()).await
}

/// `set_time_travel` with a JSON request, answered as JSON.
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

fn refused(result: Result<Value, ApiError>) -> ApiError {
    match result {
        Ok(value) => panic!("expected a refusal, got {value}"),
        Err(err) => err,
    }
}

fn open_trades(state: &AppState) -> Vec<Value> {
    wire(&service::trades(state).expect("the open book"))["trades"]
        .as_array()
        .unwrap()
        .clone()
}

fn closed_trades(state: &AppState) -> Vec<Value> {
    wire(&service::trades_closed(state).expect("the closed book"))["trades"]
        .as_array()
        .unwrap()
        .clone()
}

fn names(trades: &[Value]) -> Vec<String> {
    let mut names: Vec<String> = trades
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    names.sort();
    names
}

fn named<'a>(trades: &'a [Value], name: &str) -> &'a Value {
    trades
        .iter()
        .find(|t| t["name"] == name)
        .unwrap_or_else(|| panic!("no {name} in {trades:?}"))
}

fn ids_by_name(state: &AppState) -> Vec<(String, String)> {
    let mut ids: Vec<(String, String)> = state
        .book()
        .book
        .trades
        .iter()
        .map(|t| (t.trade.name.clone(), t.trade.id.clone()))
        .collect();
    ids.sort();
    ids
}

// --------------------------------------------------------------- the control

#[tokio::test]
async fn the_demo_has_history_and_starts_live_with_every_forward_step_disabled() {
    let state = demo_book().await;
    let time = wire(&service::time_travel(&state));
    assert_eq!(time["available"], true, "{time}");
    assert_eq!(time["reason"], Value::Null);
    assert_eq!(time["provider"], "fixture");
    assert_eq!(time["live"], true);
    assert_eq!(time["at"], rfc(present()));
    assert_eq!(time["present"], rfc(present()));
    assert_eq!(time["date"], "2026-08-31");
    // 366 days of synthetic history before the anchor (the present).
    assert_eq!(time["earliest"], "2025-08-30");
    assert_eq!(time["session"]["open"], rfc(ny(2026, 8, 31, 9, 30)));
    assert_eq!(time["session"]["close"], rfc(ny(2026, 8, 31, 16, 0)));
    assert_eq!(time["timezone"], "America/New_York");
    let steps = &time["steps"];
    for plus in ["plus_15m", "plus_1h", "plus_1d"] {
        assert_eq!(steps[plus], Value::Null, "{plus} at Live: {steps}");
    }
    assert_eq!(steps["minus_15m"], rfc(ny(2026, 8, 31, 11, 45)));
    assert_eq!(steps["minus_1h"], rfc(ny(2026, 8, 31, 11, 0)));
    // Monday minus a trading day is the Friday before.
    assert_eq!(steps["minus_1d"], rfc(ny(2026, 8, 28, 12, 0)));
    assert!(state.travelling_at().is_none());
    let snapshot = wire(&service::market_snapshot(&state).unwrap());
    assert_eq!(snapshot["historical"], false, "{snapshot}");
}

/// A real configuration has no provider of historical option prices: the
/// control is there, disabled, and says why; every move away from Live is
/// refused and Live itself is a harmless success.
#[tokio::test]
async fn without_a_history_provider_the_control_is_disabled_and_says_why() {
    let mut config: Config = demo::demo_config(demo::scratch_dir());
    config.market.spot_sources = Vec::new();
    config.market.option_sources = Vec::new();
    config.yfinance.enabled = false;
    // Theta Data is the history provider of a real configuration; with it
    // off there is none (`tests/thetadata.rs` covers it on).
    config.thetadata.enabled = false;
    let options = AppOptions {
        demo: false,
        dev: false,
        valuation_date: Some(demo::valuation_date()),
        clock: demo::clock(),
        source_override: Some(wingspan_app::source::SourceRef::Csv {
            path: demo::demo_book_root().join("legs.csv"),
        }),
        ..AppOptions::default()
    };
    let state = AppState::build(config, options).await.expect("the book");
    let time = wire(&service::time_travel(&state));
    assert_eq!(time["available"], false, "{time}");
    assert_eq!(
        time["reason"],
        "Option data is not available for past times: no configured market-data provider has \
         historical option prices."
    );
    assert_eq!(time["provider"], Value::Null);
    assert_eq!(time["earliest"], Value::Null);
    assert_eq!(time["live"], true);
    for (name, step) in time["steps"].as_object().unwrap() {
        assert_eq!(*step, Value::Null, "{name}");
    }
    for request in [
        json!({ "step": "-1d" }),
        json!({ "at": "2026-08-25T16:00:00Z" }),
        json!({ "date": "2026-08-25" }),
    ] {
        let err = refused(go(&state, request.clone()).await);
        assert_eq!(
            (err.status(), err.slug),
            (422, "history-unavailable"),
            "{request}"
        );
    }
    assert!(state.set_time(Some(ny(2026, 8, 25, 12, 0))).await.is_err());
    assert!(state.travelling_at().is_none());
    let live = go(&state, json!({ "live": true }))
        .await
        .expect("Live is fine");
    assert_eq!(live["live"], true);
}

#[tokio::test]
async fn a_request_must_be_exactly_one_well_formed_move() {
    let state = demo_book().await;
    for request in [
        json!({}),
        json!({ "live": true, "step": "-1d" }),
        json!({ "live": false }),
        json!({ "step": "-2d" }),
        json!({ "at": "yesterday" }),
        json!({ "date": "08/25/2026" }),
        json!({ "date": "2026-08-25", "time": "noon" }),
        json!({ "time": "10:00" }),
    ] {
        let err = refused(go(&state, request.clone()).await);
        assert_eq!((err.status(), err.slug), (400, "bad-request"), "{request}");
    }
    // Saturday, a holiday, and the future are out of range, with a sentence.
    for (request, says) in [
        (json!({ "date": "2026-08-29" }), "closed on 2026-08-29"),
        (json!({ "date": "2026-07-03" }), "closed on 2026-07-03"),
        (json!({ "date": "2026-09-01" }), "in the future"),
        (json!({ "step": "+15m" }), "nothing after the present"),
        (
            json!({ "at": rfc(present() + Duration::minutes(20)) }),
            "in the future",
        ),
    ] {
        let err = refused(go(&state, request.clone()).await);
        assert_eq!((err.status(), err.slug), (422, "out-of-range"), "{request}");
        assert!(err.detail.contains(says), "{request}: {}", err.detail);
    }
    assert!(state.travelling_at().is_none(), "nothing moved");
}

// ------------------------------------------------------------- the book

/// The user's example: a trade placed on a day is not there the day before.
#[tokio::test]
async fn on_08_25_only_the_strangle_is_open_and_the_put_spread_is_closed() {
    let state = demo_book().await;
    let live_ids = ids_by_name(&state);
    let mut events = state.subscribe();

    let time = go(&state, json!({ "date": "2026-08-25" })).await.unwrap();
    // From Live inside the session, a date alone keeps the present's time.
    assert_eq!(time["at"], rfc(ny(2026, 8, 25, 12, 0)), "{time}");
    assert_eq!(time["live"], false);
    assert_eq!(
        events.try_recv().unwrap(),
        ServerEvent::TradesChanged {
            reason: TradesChangedReason::Reload
        }
    );

    let open = open_trades(&state);
    assert_eq!(names(&open), ["Oct Strangle"]);
    assert_eq!(names(&closed_trades(&state)), ["Sep Put Spread"]);

    // Ids are minted over every row, whatever the cut-off: the SPA keys its
    // selection on them.
    let travelled = ids_by_name(&state);
    for pair in &travelled {
        assert!(live_ids.contains(pair), "{pair:?} not in {live_ids:?}");
    }
}

/// 10:12:35 Chicago is 11:12:35 New York: at 10:00 New York the strangle
/// has not been placed yet; at 11:15 it has.
#[tokio::test]
async fn a_same_day_open_follows_its_own_clock_time() {
    let state = demo_book().await;
    go(&state, json!({ "date": "2026-08-24", "time": "10:00" }))
        .await
        .unwrap();
    assert!(open_trades(&state).is_empty(), "{:?}", open_trades(&state));
    assert_eq!(names(&closed_trades(&state)), ["Sep Put Spread"]);

    go(&state, json!({ "date": "2026-08-24", "time": "11:15" }))
        .await
        .unwrap();
    assert_eq!(names(&open_trades(&state)), ["Oct Strangle"]);
}

/// A date-only close applies from the next day: the put spread is open on
/// every day it was held for any part of.
#[tokio::test]
async fn a_date_only_close_applies_from_the_next_day() {
    let state = demo_book().await;
    for (at, open) in [
        (ny(2026, 8, 20, 12, 0), true),
        (ny(2026, 8, 21, 9, 30), true),
        (ny(2026, 8, 21, 16, 0), true),
        (ny(2026, 8, 24, 9, 30), false),
    ] {
        go_to(&state, at).await;
        let open_now = names(&open_trades(&state)).contains(&"Sep Put Spread".to_owned());
        assert_eq!(open_now, open, "Sep Put Spread open at {at}");
        let closed_now = names(&closed_trades(&state)).contains(&"Sep Put Spread".to_owned());
        assert_eq!(closed_now, !open, "Sep Put Spread closed at {at}");
    }
}

#[tokio::test]
async fn before_the_first_trade_the_book_is_empty() {
    let state = demo_book().await;
    go(&state, json!({ "date": "2026-08-07" })).await.unwrap();
    assert!(state.book().book.trades.is_empty());
    assert!(open_trades(&state).is_empty());
    assert!(closed_trades(&state).is_empty());
    assert!(state.book().contracts.is_empty());
}

/// Everything is measured from the selected instant: the snapshot is the
/// market at it, DTE and DIT count from its date.
#[tokio::test]
async fn the_market_and_the_clock_are_the_selected_instants() {
    let state = demo_book().await;
    let live_spot = state.snapshot().unwrap().spot.last;
    let live = named(&open_trades(&state), "Oct Strangle").clone();

    let at = ny(2026, 8, 25, 14, 30);
    go_to(&state, at).await;
    assert_eq!(state.now(), at);
    assert_eq!(state.wall_now(), present());
    assert_eq!(state.valuation_date(), day(2026, 8, 25));
    assert_eq!(state.today(), day(2026, 8, 25));

    let snapshot = state.snapshot().unwrap();
    assert_eq!(snapshot.as_of, at);
    assert_eq!(snapshot.spot.as_of, at);
    assert_ne!(
        snapshot.spot.last, live_spot,
        "the synthetic history wanders"
    );
    assert!(state.market.in_history());
    let dto = wire(&service::market_snapshot(&state).unwrap());
    assert_eq!(dto["historical"], true, "{dto}");
    assert_eq!(dto["as_of"], rfc(at));

    let trades = wire(&service::trades(&state).unwrap());
    assert_eq!(trades["as_of"], rfc(at));
    let strangle = named(trades["trades"].as_array().unwrap(), "Oct Strangle");
    // 2026-10-16 - 2026-08-25 = 52; opened 08-24.
    assert_eq!(strangle["dte"], 52, "{strangle}");
    assert_eq!(strangle["dit"], 1);
    assert_eq!(
        live["dte"].as_i64().unwrap() - strangle["dte"].as_i64().unwrap(),
        -6
    );
    // Priced at the historical market, not today's.
    assert_ne!(strangle["value"], live["value"]);
    // Every open leg is quoted at T.
    let quoted = snapshot
        .quotes
        .iter()
        .map(|q| q.contract.clone())
        .collect::<Vec<OptionContract>>();
    for contract in &state.book().contracts {
        assert!(
            quoted.contains(&contract.proxy_contract()),
            "{contract:?} unquoted"
        );
    }
    assert!(snapshot.quotes.iter().all(|q| q.as_of == at));
}

#[tokio::test]
async fn live_restores_the_live_book_and_the_live_snapshot() {
    let state = demo_book().await;
    let live_ids = ids_by_name(&state);
    let live_snapshot = state.snapshot().unwrap();
    let live_trades = names(&open_trades(&state));

    go_to(&state, ny(2026, 8, 25, 12, 0)).await;
    assert_ne!(names(&open_trades(&state)), live_trades);

    let mut events = state.subscribe();
    let time = go(&state, json!({ "live": true })).await.unwrap();
    assert_eq!(time["live"], true);
    assert_eq!(time["at"], rfc(present()));
    assert_eq!(
        events.try_recv().unwrap(),
        ServerEvent::TradesChanged {
            reason: TradesChangedReason::Reload
        }
    );
    assert!(state.travelling_at().is_none());
    assert!(!state.market.in_history());
    assert_eq!(state.now(), present());
    assert_eq!(state.valuation_date(), day(2026, 8, 31));
    assert_eq!(ids_by_name(&state), live_ids);
    assert_eq!(names(&open_trades(&state)), live_trades);
    // The live snapshot from before the trip is back on screen at once.
    let snapshot = state.snapshot().unwrap();
    assert!(Arc::ptr_eq(&snapshot, &live_snapshot));
    assert_eq!(
        wire(&service::market_snapshot(&state).unwrap())["historical"],
        false
    );
    // A live refresh is live again.
    let fresh = state.market.refresh_once().await.unwrap();
    assert_eq!(fresh.as_of, present());
    assert_eq!(fresh.spot.last, live_snapshot.spot.last);

    // Live when already live: a no-op that succeeds and emits nothing.
    let mut events = state.subscribe();
    go(&state, json!({ "live": true })).await.unwrap();
    assert!(events.try_recv().is_err());
}

// ------------------------------------------------------------ refusals

#[tokio::test]
async fn the_future_is_refused_and_nothing_moves() {
    let state = demo_book().await;
    let err = state
        .set_time(Some(present() + Duration::minutes(15)))
        .await
        .unwrap_err();
    assert_eq!((err.status(), err.slug), (422, "out-of-range"));
    assert!(state.travelling_at().is_none());
    // The present itself is fine (the anchor of a grid-aligned present).
    go_to(&state, present()).await;
    assert_eq!(state.travelling_at(), Some(present()));
    let time = wire(&service::time_travel(&state));
    assert_eq!(time["live"], false);
    assert_eq!(time["steps"]["plus_15m"], Value::Null, "{time}");
}

/// Fetch-then-commit: a move the provider cannot serve changes nothing at
/// all — not the clock, not the book, not the snapshot.
#[tokio::test]
async fn a_time_before_the_history_is_refused_and_nothing_changes() {
    let state = demo_book().await;
    for travelling in [false, true] {
        if travelling {
            go_to(&state, ny(2026, 8, 25, 12, 0)).await;
        }
        let (now, book, snapshot, travel) = (
            state.now(),
            state.book(),
            state.snapshot().unwrap(),
            state.travelling_at(),
        );
        let mut events = state.subscribe();
        let err = refused(go(&state, json!({ "date": "2025-06-02", "time": "10:00" })).await);
        assert_eq!(
            (err.status(), err.slug),
            (422, "no-history"),
            "{}",
            err.detail
        );
        assert!(
            err.detail.contains("2025-06-02 10:00 New York time"),
            "{}",
            err.detail
        );
        assert!(err.detail.contains("2025-08-30"), "{}", err.detail);
        assert_eq!(state.now(), now);
        assert_eq!(state.travelling_at(), travel);
        assert!(Arc::ptr_eq(&state.book(), &book));
        assert!(Arc::ptr_eq(&state.snapshot().unwrap(), &snapshot));
        assert_eq!(state.market.in_history(), travelling);
        assert!(events.try_recv().is_err(), "no event for a refused move");
    }
}

// ------------------------------------------------------------- stepping

#[tokio::test]
async fn steps_follow_the_session_grid() {
    let state = demo_book().await;
    // From Live, back a day: Friday at the same time.
    let time = go(&state, json!({ "step": "-1d" })).await.unwrap();
    assert_eq!(time["at"], rfc(ny(2026, 8, 28, 12, 0)));
    let steps = &time["steps"];
    assert_eq!(steps["plus_15m"], rfc(ny(2026, 8, 28, 12, 15)));
    assert_eq!(steps["plus_1h"], rfc(ny(2026, 8, 28, 13, 0)));
    // Monday 12:00 is the present itself, which is allowed.
    assert_eq!(steps["plus_1d"], rfc(present()));
    assert_eq!(steps["minus_1d"], rfc(ny(2026, 8, 27, 12, 0)));

    // To the close, then one more quarter: Monday's open.
    let time = go(&state, json!({ "date": "2026-08-28", "time": "15:45" }))
        .await
        .unwrap();
    assert_eq!(time["steps"]["plus_15m"], rfc(ny(2026, 8, 28, 16, 0)));
    let time = go(&state, json!({ "step": "+15m" })).await.unwrap();
    assert_eq!(time["at"], rfc(ny(2026, 8, 28, 16, 0)));
    let time = go(&state, json!({ "step": "+15m" })).await.unwrap();
    assert_eq!(time["at"], rfc(ny(2026, 8, 31, 9, 30)));
    // ...and back over the weekend to Friday's close.
    let time = go(&state, json!({ "step": "-15m" })).await.unwrap();
    assert_eq!(time["at"], rfc(ny(2026, 8, 28, 16, 0)));

    // Late in a day, a day forward past the present is disabled.
    let time = go(&state, json!({ "date": "2026-08-28", "time": "15:00" }))
        .await
        .unwrap();
    assert_eq!(time["steps"]["plus_1d"], Value::Null, "{time}");
    let err = refused(go(&state, json!({ "step": "+1d" })).await);
    assert_eq!(err.slug, "out-of-range");

    // A date alone keeps the time of day being looked at; an odd time is
    // floored to the grid; a time after the close is the close.
    let time = go(&state, json!({ "date": "2026-08-26" })).await.unwrap();
    assert_eq!(time["at"], rfc(ny(2026, 8, 26, 15, 0)));
    let time = go(&state, json!({ "date": "2026-08-26", "time": "10:07" }))
        .await
        .unwrap();
    assert_eq!(time["at"], rfc(ny(2026, 8, 26, 10, 0)));
    let time = go(&state, json!({ "date": "2026-08-26", "time": "18:30" }))
        .await
        .unwrap();
    assert_eq!(time["at"], rfc(ny(2026, 8, 26, 16, 0)));
    // An `at` is anchored onto the grid, never later than asked.
    let time = go(&state, json!({ "at": rfc(ny(2026, 8, 26, 10, 44)) }))
        .await
        .unwrap();
    assert_eq!(time["at"], rfc(ny(2026, 8, 26, 10, 30)));
    // Today, later than the present: the latest moment there is.
    let time = go(&state, json!({ "date": "2026-08-31", "time": "15:00" }))
        .await
        .unwrap();
    assert_eq!(time["at"], rfc(present()));
}

/// The first and last days of the history: a minus step that would leave it
/// is disabled.
#[tokio::test]
async fn a_step_before_the_history_is_disabled() {
    let state = demo_book().await;
    // 2025-09-02 (Tuesday after Labor Day) at 12:00: one trading day back is
    // Friday 2025-08-29, before the first instant (2025-08-30 12:00).
    let time = go(&state, json!({ "date": "2025-09-02", "time": "12:00" }))
        .await
        .unwrap();
    assert_eq!(time["earliest"], "2025-08-30");
    assert_eq!(time["steps"]["minus_1d"], Value::Null, "{time}");
    assert_eq!(time["steps"]["minus_15m"], rfc(ny(2025, 9, 2, 11, 45)));
    let err = refused(go(&state, json!({ "step": "-1d" })).await);
    assert_eq!(err.slug, "no-history");
}

/// Two step clicks racing are applied one after the other: each starts
/// where the previous one landed.
#[tokio::test]
async fn racing_steps_apply_in_turn() {
    let state = demo_book().await;
    let request =
        || -> dto::TimeTravelRequest { serde_json::from_value(json!({ "step": "-15m" })).unwrap() };
    let (a, b) = tokio::join!(
        service::set_time_travel(&state, request()),
        service::set_time_travel(&state, request()),
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(state.travelling_at(), Some(ny(2026, 8, 31, 11, 30)));
}

// ------------------------------------------------- loads while travelling

/// Every way a book is (re)loaded while travelling publishes the as-of
/// book, and asks for the new universe to be quoted at the instant.
#[tokio::test]
async fn a_reload_while_travelling_publishes_the_as_of_book() {
    let state = demo_book().await;
    go_to(&state, ny(2026, 8, 25, 12, 0)).await;
    state.reload(TradesChangedReason::Reload).await.unwrap();
    assert_eq!(names(&open_trades(&state)), ["Oct Strangle"]);
    assert_eq!(state.valuation_date(), day(2026, 8, 25));
    state.refetch().await.unwrap();
    assert_eq!(names(&open_trades(&state)), ["Oct Strangle"]);
    // The date never rolls while travelling.
    assert!(!state.valuation_date_is_stale());
    assert!(!state.roll_valuation_date().await.unwrap());
    assert_eq!(state.travelling_at(), Some(ny(2026, 8, 25, 12, 0)));
}

/// A modeled contract registered at the instant is quoted at the instant.
#[tokio::test]
async fn modeled_contracts_are_quoted_at_the_instant() {
    let state = demo_book().await;
    let at = ny(2026, 8, 25, 12, 0);
    go_to(&state, at).await;
    let contract = OptionContract::from_tos_code_any("SPX261016P7000", 100).expect("a TOS code");
    let outcome = state
        .set_model_contracts(vec![contract.clone()])
        .await
        .unwrap();
    assert!(outcome.refreshed, "{outcome:?}");
    assert!(outcome.missing.is_empty(), "{outcome:?}");
    let snapshot = state.snapshot().unwrap();
    assert_eq!(snapshot.as_of, at);
    assert!(state.market.in_history());
    assert!(snapshot.quotes.iter().any(|q| q.contract == contract));
}

/// Nothing about the past is persisted: neither the close ledger nor the
/// market snapshot cache is written while travelling — not by a refresh,
/// not by the close recorder, not by an explicit observe.
#[tokio::test]
async fn the_ledger_and_the_snapshot_cache_are_not_written_while_travelling() {
    let state_dir = demo::scratch_dir();
    let state = demo_book_in(&state_dir).await;
    let _recorder = state.spawn_close_recorder();
    let dir = state_dir.join("demo");
    let files = |dir: &Path| -> Vec<(PathBuf, Vec<u8>)> {
        let mut files: Vec<(PathBuf, Vec<u8>)> = fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .map(|p| {
                let bytes = fs::read(&p).unwrap();
                (p, bytes)
            })
            .collect();
        files.sort();
        files
    };
    let before = files(&dir);
    assert!(
        before.iter().any(|(p, _)| p.ends_with("closes.json")),
        "{before:?}"
    );

    let at = ny(2026, 8, 25, 12, 0);
    go_to(&state, at).await;
    state.market.refresh_once().await.unwrap();
    let snapshot = state.snapshot().unwrap();
    state.observe_snapshot(&snapshot);
    go_to(&state, ny(2026, 8, 25, 16, 0)).await;
    state.market.refresh_once().await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    assert_eq!(
        files(&dir),
        before,
        "nothing under {} changed",
        dir.display()
    );
    assert_eq!(
        state.closes().for_underlying("SPX").print(day(2026, 8, 25)),
        None
    );
}

// ------------------------------------------------------- model accounts

const SEEDED_LEVEL: f64 = 7000.0;

/// A model account `Lab` on the demo wiring with nothing in it, selected —
/// and the close ledger seeded with a "final" print for 2026-08-21 seen on
/// 08-27, after the instants the tests look at.
async fn lab() -> (Arc<AppState>, PathBuf) {
    let state_dir = demo::scratch_dir();
    let ledger = state_dir.join("demo");
    fs::create_dir_all(&ledger).unwrap();
    fs::write(
        ledger.join("closes.json"),
        json!({ "2026-08-21": { "level": SEEDED_LEVEL, "seen": "2026-08-27T20:00:00Z", "final": true } })
            .to_string(),
    )
    .unwrap();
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
    (state, state_dir)
}

fn october(strike: f64) -> Value {
    json!({
        "underlying": "SPX", "root": "SPX", "expiry": "2026-10-16",
        "settlement": "am", "strike": strike, "right": "put", "multiplier": 100
    })
}

async fn commit(state: &AppState, request: Value) -> Result<Value, ApiError> {
    let request: dto::CommitModelRequest =
        serde_json::from_value(request).expect("a commit request");
    service::commit_model(state, request)
        .await
        .map(|r| wire(&r))
}

fn legs_of(state: &AppState, id: &str) -> usize {
    open_trades(state)
        .iter()
        .find(|t| t["id"] == id)
        .map_or(0, |t| t["legs"].as_array().unwrap().len())
}

/// Commit at the selected instant: rows dated that day, the `Key` instant
/// on the `[trades]` clock; an earlier commit refused; a close at a later
/// instant recorded with its own time, so travelling between the open and
/// the close shows the leg open, then closed.
#[tokio::test]
async fn a_model_account_commits_at_the_selected_instant() {
    let (state, state_dir) = lab().await;
    let file = accounts::file_path(&state_dir, "lab");

    go(&state, json!({ "date": "2026-08-20", "time": "10:00" }))
        .await
        .unwrap();
    let done = commit(
        &state,
        json!({
            "legs": [
                { "contract": october(7500.0), "qty": -1, "price": 12.35 },
                { "contract": october(7400.0), "qty": 1, "price": 3.10 },
            ],
            "new_trade_name": "Put spread", "dry_run": false
        }),
    )
    .await
    .expect("a commit at the instant");
    assert_eq!(done["date"], "2026-08-20", "{done}");
    assert_eq!(done["trade"]["id"], "put-spread-2026-08-20");
    let text = fs::read_to_string(&file).unwrap();
    // 10:00 New York is 09:00 on the Chicago clock the Key is written in.
    assert!(
        text.contains("Put spread 2026-08-20||2026-08-20 09:00:00"),
        "{text}"
    );
    assert!(text.contains(",2026-08-20,"), "{text}");
    assert_eq!(legs_of(&state, "put-spread-2026-08-20"), 2);
    assert!(
        state.travelling_at().is_some(),
        "a commit does not move the clock"
    );
    assert_eq!(state.snapshot().unwrap().as_of, ny(2026, 8, 20, 10, 0));

    // Earlier than activity already in the file: refused, nothing written.
    go(&state, json!({ "date": "2026-08-19", "time": "15:00" }))
        .await
        .unwrap();
    assert_eq!(
        legs_of(&state, "put-spread-2026-08-20"),
        0,
        "not placed yet"
    );
    let err = commit(
        &state,
        json!({
            "legs": [{ "contract": october(7300.0), "qty": 1, "price": 2.0 }],
            "new_trade_name": "Early", "dry_run": false
        }),
    )
    .await
    .unwrap_err();
    assert_eq!((err.status(), err.slug), (422, "invalid-commit"));
    assert!(
        err.detail
            .contains("activity after 2026-08-19 15:00 New York time"),
        "{}",
        err.detail
    );
    assert!(err.detail.contains("2026-08-20"), "{}", err.detail);
    assert_eq!(fs::read_to_string(&file).unwrap(), text);

    // Close the short leg at 14:30 New York on the 25th.
    go(&state, json!({ "date": "2026-08-25", "time": "14:30" }))
        .await
        .unwrap();
    let close = commit(
        &state,
        json!({
            "legs": [{ "contract": october(7500.0), "qty": 1, "price": 5.0 }],
            "trade_ids": ["put-spread-2026-08-20"], "dry_run": false
        }),
    )
    .await
    .expect("a close at the instant");
    assert_eq!(close["rows_closed"], 1, "{close}");
    let text = fs::read_to_string(&file).unwrap();
    assert!(
        text.contains("Put spread 2026-08-20||2026-08-20 09:00:00||2026-08-25 13:30:00"),
        "{text}"
    );
    assert_eq!(legs_of(&state, "put-spread-2026-08-20"), 1);

    // Between the open and the close the leg is open; after it, closed.
    for (at, legs) in [
        (ny(2026, 8, 24, 12, 0), 2),
        (ny(2026, 8, 25, 14, 15), 2),
        (ny(2026, 8, 25, 14, 30), 1),
        (ny(2026, 8, 26, 9, 30), 1),
    ] {
        go_to(&state, at).await;
        assert_eq!(legs_of(&state, "put-spread-2026-08-20"), legs, "at {at}");
    }

    // Live, the commit rules are today's: no later-activity refusal.
    go(&state, json!({ "live": true })).await.unwrap();
    assert_eq!(legs_of(&state, "put-spread-2026-08-20"), 1);
    commit(
        &state,
        json!({
            "legs": [{ "contract": october(7300.0), "qty": 1, "price": 2.0 }],
            "new_trade_name": "Later", "dry_run": false
        }),
    )
    .await
    .expect("a live commit");
}

/// The user's other example: once every leg has expired the position
/// leaves Open positions. Its settlement comes from the close the history
/// provider backfilled for the expiry — never from a print the ledger only
/// saw after the instant — with no unknown-settlement warning.
#[tokio::test]
async fn a_trade_whose_legs_all_expired_is_closed_and_settled_from_the_backfill() {
    let (state, _) = lab().await;
    go(&state, json!({ "date": "2026-08-20", "time": "10:00" }))
        .await
        .unwrap();
    commit(
        &state,
        json!({
            "legs": [{
                "contract": {
                    "underlying": "SPX", "root": "SPXW", "expiry": "2026-08-21",
                    "settlement": "pm", "strike": 7800.0, "right": "put", "multiplier": 100
                },
                "qty": 1, "price": 60.0
            }],
            "new_trade_name": "Weekly", "dry_run": false
        }),
    )
    .await
    .expect("a commit");
    let id = "weekly-2026-08-20";
    assert_eq!(legs_of(&state, id), 1);

    // On its expiry day it is still held.
    go_to(&state, ny(2026, 8, 21, 12, 0)).await;
    assert_eq!(legs_of(&state, id), 1);

    // The day after: closed, on its expiry.
    let at = ny(2026, 8, 25, 12, 0);
    go_to(&state, at).await;
    assert!(
        !open_trades(&state).iter().any(|t| t["id"] == id),
        "{:?}",
        open_trades(&state)
    );
    let closed = closed_trades(&state);
    let weekly = closed
        .iter()
        .find(|t| t["id"] == id)
        .unwrap_or_else(|| panic!("{closed:?}"));
    assert_eq!(weekly["status"], "closed");
    assert_eq!(weekly["closed_on"], "2026-08-21");
    assert!(
        weekly["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .all(|w| w["code"] != "expired_leg_unknown_settlement"),
        "{weekly}"
    );

    // The close is the provider's, not the seeded print seen on 08-27.
    let fixture = FixtureSource::new(FixtureConfig::default()).with_history_anchor(present());
    let expected = fixture.history_spot(ny(2026, 8, 21, 16, 0));
    let print = state
        .closes()
        .for_underlying("SPX")
        .print_at(day(2026, 8, 21), Some(at))
        .expect("a backfilled close");
    assert!(print.is_final);
    assert!(
        (print.level - expected).abs() < 1e-9,
        "{print:?} vs {expected}"
    );
    assert!((print.level - SEEDED_LEVEL).abs() > 1.0);
    let settled = (7800.0 - expected).max(0.0);
    let pnl = weekly["pnl_total"].as_f64().unwrap();
    let fees = weekly["fees"].as_f64().unwrap();
    assert!(
        ((settled - 60.0) * 100.0 - fees - pnl).abs() < 0.011,
        "pnl {pnl} vs settlement {settled}, fees {fees}"
    );

    // Live, the ledger's own final print (seen 08-27, before the present)
    // values it — the backfill never replaces a recorded final.
    go(&state, json!({ "live": true })).await.unwrap();
    let weekly = closed_trades(&state)
        .into_iter()
        .find(|t| t["id"] == id)
        .unwrap();
    let pnl = weekly["pnl_total"].as_f64().unwrap();
    let settled = 7800.0 - SEEDED_LEVEL;
    assert!(
        ((settled - 60.0) * 100.0 - fees - pnl).abs() < 0.011,
        "live pnl {pnl} vs settlement {settled}"
    );
}

/// A close with no time of day (an expired close is dated its expiry and has
/// none) is applied by the as-of book only from the next day, so on its own
/// day the leg is shown open. A commit there must be refused as later
/// activity: the whole file already holds that row closed, and letting the
/// commit through would add a phantom position instead of closing the leg
/// the trader sees.
#[tokio::test]
async fn a_commit_on_the_day_of_a_date_only_close_is_refused() {
    let (state, state_dir) = lab().await;
    let file = accounts::file_path(&state_dir, "lab");
    let weekly = json!({
        "underlying": "SPX", "root": "SPXW", "expiry": "2026-08-21",
        "settlement": "pm", "strike": 7800.0, "right": "put", "multiplier": 100
    });
    go(&state, json!({ "date": "2026-08-20", "time": "10:00" }))
        .await
        .unwrap();
    commit(
        &state,
        json!({
            "legs": [
                { "contract": weekly, "qty": 1, "price": 60.0 },
                { "contract": october(7400.0), "qty": 1, "price": 3.10 },
            ],
            "new_trade_name": "Mixed", "dry_run": false
        }),
    )
    .await
    .expect("a commit");
    let id = "mixed-2026-08-20";

    // Live: record the expired leg's settlement (Close + Commit) — dated its
    // expiry, with no clock time.
    go(&state, json!({ "live": true })).await.unwrap();
    commit(
        &state,
        json!({
            "legs": [{ "contract": weekly, "qty": -1, "price": 0.0 }],
            "trade_ids": [id], "dry_run": false
        }),
    )
    .await
    .expect("the expired close");
    let text = fs::read_to_string(&file).unwrap();
    assert!(text.contains(",2026-08-21,"), "{text}");

    // On the expiry day the leg is shown held…
    go(&state, json!({ "date": "2026-08-21", "time": "12:00" }))
        .await
        .unwrap();
    assert_eq!(legs_of(&state, id), 2);
    // …and closing it there is refused, not booked as a new short.
    let err = commit(
        &state,
        json!({
            "legs": [{ "contract": weekly, "qty": -1, "price": 40.0 }],
            "trade_ids": [id], "dry_run": false
        }),
    )
    .await
    .unwrap_err();
    assert_eq!((err.status(), err.slug), (422, "invalid-commit"));
    assert!(
        err.detail
            .contains("the end of 2026-08-21, a close with no time of day"),
        "{}",
        err.detail
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), text, "nothing written");

    // The next day the close has happened, in the book and for the guard.
    go(&state, json!({ "date": "2026-08-24", "time": "10:00" }))
        .await
        .unwrap();
    assert_eq!(legs_of(&state, id), 1);
    commit(
        &state,
        json!({
            "legs": [{ "contract": october(7400.0), "qty": -1, "price": 3.5 }],
            "trade_ids": [id], "dry_run": true
        }),
    )
    .await
    .expect("a commit after the close's day goes through");
}

/// The futures the transports await must be `Send` (Tauri commands, axum
/// handlers): the travel gate is a `std` mutex and must never be held
/// across an `.await`.
#[tokio::test]
async fn the_time_travel_futures_are_send() {
    fn send<T: Send>(_: &T) {}
    let state = demo_book().await;
    let request: dto::TimeTravelRequest = serde_json::from_value(json!({ "live": true })).unwrap();
    let future = service::set_time_travel(&state, request);
    send(&future);
    future.await.unwrap();
    let future = state.set_time(None);
    send(&future);
    future.await.unwrap();
}
