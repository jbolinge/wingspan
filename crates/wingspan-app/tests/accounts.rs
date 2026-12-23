//! Accounts and `commit_model`, end to end at the service level: create a
//! model account, select it, commit modeled legs into its file, close and
//! partly close them, and read the book back from disk — plus every refusal
//! (read-only sources, unpriced legs, bad names) and the promise that Clear
//! never touches an account's files.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};
use wingspan_app::config::Config;
use wingspan_app::source::SourceRequest;
use wingspan_app::state::{AppOptions, AppState, ServerEvent, TradesChangedReason};
use wingspan_app::{accounts, demo, dto, saved_source, service};

const ID: &str = "1AbCdEfGhIjKlMnOpQrStUvWxYz0123456789abcd";

fn wire<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("every response DTO serialises")
}

/// The demo app with nothing chosen yet: `Empty` until a test picks one.
async fn bare(state_dir: &Path) -> Arc<AppState> {
    let mut config: Config = demo::demo_config(state_dir.to_path_buf());
    config.trades.root = None;
    AppState::build(
        config,
        AppOptions {
            source_override: None,
            ..demo::demo_options()
        },
    )
    .await
    .expect("the app builds")
}

fn october(strike: f64, right: &str) -> Value {
    json!({
        "underlying": "SPX", "root": "SPX", "expiry": "2026-10-16",
        "settlement": "am", "strike": strike, "right": right, "multiplier": 100
    })
}

fn commit_request(request: Value) -> dto::CommitModelRequest {
    serde_json::from_value(request).expect("a commit request")
}

fn create_request(request: Value) -> dto::CreateAccountRequest {
    serde_json::from_value(request).expect("a create request")
}

async fn create(state: &Arc<AppState>, name: &str) -> dto::CreateAccountResponse {
    service::create_account(state, create_request(json!({ "name": name })))
        .await
        .expect("an account")
}

fn account_file(state_dir: &Path, id: &str) -> PathBuf {
    accounts::file_path(state_dir, id)
}

fn slug<T: std::fmt::Debug>(result: Result<T, wingspan_app::error::ApiError>) -> String {
    result.expect_err("refused").slug.to_string()
}

/// A put spread, priced by the caller: short 7500, long 7400.
fn spread(short: f64, long: f64) -> Value {
    json!([
        { "contract": october(7500.0, "put"), "qty": -1, "price": short },
        { "contract": october(7400.0, "put"), "qty": 1, "price": long },
    ])
}

// ------------------------------------------------------------- the lifecycle

#[tokio::test]
async fn a_new_account_is_selected_and_is_an_empty_clean_book() {
    let state_dir = demo::scratch_dir();
    let state = bare(&state_dir).await;
    let created = create(&state, "Iron fly lab").await;

    let body = wire(&created);
    assert_eq!(body["account"]["id"], "iron-fly-lab");
    assert_eq!(body["account"]["kind"], "model");
    assert_eq!(body["account"]["active"], true);
    assert_eq!(body["account"]["writable"], true);
    assert_eq!(body["account"]["fees"]["fee_per_contract"], 1.26);
    assert_eq!(body["account"]["fees"]["fee_per_contract_xsp"], 1.26);
    assert_eq!(body["trade_source"]["kind"], "csv");
    assert_eq!(body["trade_source"]["open_trades"], 0);
    assert_eq!(body["trade_source"]["closed_trades"], 0);
    assert_eq!(body["trade_source"]["account"]["writable"], true);
    assert_eq!(body["trade_source"]["account"]["id"], "iron-fly-lab");

    // A header-only Legs CSV is a valid empty book: not one warning.
    let warnings = wire(&service::warnings(&state));
    assert_eq!(warnings["warnings"], json!([]), "{warnings}");

    // The model file is not a "recent" source.
    assert!(saved_source::recent(&state_dir).is_empty());
}

#[tokio::test]
async fn commit_opens_a_new_trade_then_closes_it_and_the_book_reads_back_from_disk() {
    let state_dir = demo::scratch_dir();
    let state = bare(&state_dir).await;
    create(&state, "Lab").await;
    let mut events = state.subscribe();

    // A dry run answers and writes nothing.
    let dry = service::commit_model(
        &state,
        commit_request(json!({
            "legs": spread(12.35, 3.1), "new_trade_name": "Put spread", "dry_run": true
        })),
    )
    .await
    .expect("a dry run");
    let dry = wire(&dry);
    assert_eq!(dry["committed"], false);
    assert_eq!(dry["rows_added"], 2);
    assert_eq!(dry["trade"]["new"], true);
    assert_eq!(dry["trade"]["id"], "put-spread-2026-08-31");
    let path = account_file(&state_dir, "lab");
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        format!("{}\n", wingspan_core::commit::CANONICAL_HEADER)
    );
    assert!(!accounts::backup_path(&state_dir, "lab").exists());
    assert_eq!(service::trade_source(&state).open_trades, 0);

    // The real thing.
    let done = wire(
        &service::commit_model(
            &state,
            commit_request(json!({
                "legs": spread(12.35, 3.1), "new_trade_name": " Put spread ", "dry_run": false
            })),
        )
        .await
        .expect("a commit"),
    );
    assert_eq!(done["committed"], true);
    assert_eq!(done["date"], "2026-08-31");
    assert_eq!(done["fees"], 2.52);
    // sold 12.35, bought 3.10 (x100), two 1.26 fees
    assert_eq!(done["net_cash"], 925.0 - 2.52);
    assert_eq!(done["trades_open"], 1);
    assert_eq!(done["legs"][0]["price_source"], "given");

    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains(",SELL,1,2026-08-31,12.35,"), "{text}");
    assert!(text.contains("SPX261016P7400"), "{text}");
    assert!(
        text.contains("Put spread 2026-08-31||2026-08-31 "),
        "{text}"
    );
    // .bak holds the previous content
    assert_eq!(
        fs::read_to_string(accounts::backup_path(&state_dir, "lab")).unwrap(),
        format!("{}\n", wingspan_core::commit::CANONICAL_HEADER)
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for p in [path.clone(), accounts::backup_path(&state_dir, "lab")] {
            assert_eq!(fs::metadata(p).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
    // the book was reloaded from the file and an event went out
    let source = service::trade_source(&state);
    assert_eq!((source.open_trades, source.closed_trades), (1, 0));
    assert_eq!(source.legs, 2);
    let mut saw = false;
    while let Ok(ServerEvent::TradesChanged { reason }) = events.try_recv() {
        saw |= reason == TradesChangedReason::Reload;
    }
    assert!(saw, "no trades_changed {{reload}}");
    // and a fresh load of the same bytes agrees
    let reread = wire(&service::trades(&state).unwrap());
    assert_eq!(reread["trades"].as_array().unwrap().len(), 1);

    // Close half of it: buy back the short, which splits nothing (qty 1)...
    let close = wire(
        &service::commit_model(
            &state,
            commit_request(json!({
                "legs": [{ "contract": october(7500.0, "put"), "qty": 1, "price": 5.0 }],
                "trade_ids": ["put-spread-2026-08-31"], "dry_run": false
            })),
        )
        .await
        .expect("a close"),
    );
    assert_eq!(close["rows_closed"], 1);
    assert_eq!(close["rows_added"], 0);
    assert_eq!(close["trade"], Value::Null);
    assert_eq!(close["lines"][0]["action"], "close");
    assert_eq!(close["lines"][0]["side"], "buy");
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains(",2026-08-31,5.00,"), "{text}");
    assert!(text.contains(",Closed,2.52,"), "{text}");
    // the .bak is now the previous commit's file
    assert!(fs::read_to_string(accounts::backup_path(&state_dir, "lab"))
        .unwrap()
        .contains("Open"));
}

#[tokio::test]
async fn a_partial_close_splits_the_row_and_keeps_the_trade_together() {
    let state_dir = demo::scratch_dir();
    let state = bare(&state_dir).await;
    create(&state, "Lab").await;
    service::commit_model(
        &state,
        commit_request(json!({
            "legs": [{ "contract": october(7500.0, "put"), "qty": 4, "price": 10.0 }],
            "new_trade_name": "Long puts", "dry_run": false
        })),
    )
    .await
    .unwrap();
    let done = wire(
        &service::commit_model(
            &state,
            commit_request(json!({
                "legs": [{ "contract": october(7500.0, "put"), "qty": -1, "price": 12.0 }],
                "trade_ids": ["long-puts-2026-08-31"], "dry_run": false
            })),
        )
        .await
        .unwrap(),
    );
    assert_eq!(
        (done["rows_closed"].as_u64(), done["rows_split"].as_u64()),
        (Some(1), Some(1))
    );
    let text = fs::read_to_string(account_file(&state_dir, "lab")).unwrap();
    let rows: Vec<&str> = text.lines().skip(1).collect();
    assert_eq!(rows.len(), 2, "{text}");
    assert!(
        rows[0].contains(",BUY,1,2026-08-31,10.00,2026-08-31,12.00,"),
        "{text}"
    );
    assert!(rows[1].contains(",BUY,3,2026-08-31,10.00,,,"), "{text}");
    let source = service::trade_source(&state);
    assert_eq!((source.open_trades, source.closed_trades), (1, 0));
}

#[tokio::test]
async fn a_leg_without_a_price_needs_a_quote_with_a_mark() {
    let state_dir = demo::scratch_dir();
    let state = bare(&state_dir).await;
    create(&state, "Lab").await;
    // No quote for this strike yet: refused, naming it, nothing written.
    let refused = service::commit_model(
        &state,
        commit_request(json!({
            "legs": [{ "contract": october(7350.0, "put"), "qty": 1 }],
            "new_trade_name": "T", "dry_run": false
        })),
    )
    .await
    .expect_err("unpriced");
    assert_eq!(refused.slug, "commit-unpriced");
    assert!(refused.detail.contains("SPX261016P7350"), "{refused}");
    assert_eq!(
        fs::read_to_string(account_file(&state_dir, "lab"))
            .unwrap()
            .lines()
            .count(),
        1
    );

    // Register the contract with the market, and its mark is the price.
    service::set_model_contracts(
        &state,
        serde_json::from_value(json!({ "contracts": [october(7350.0, "put")] })).unwrap(),
    )
    .await
    .unwrap();
    let done = wire(
        &service::commit_model(
            &state,
            commit_request(json!({
                "legs": [{ "contract": october(7350.0, "put"), "qty": 1 }],
                "new_trade_name": "T", "dry_run": true
            })),
        )
        .await
        .expect("priced at the mark"),
    );
    assert_eq!(done["legs"][0]["price_source"], "mark");
    assert!(done["legs"][0]["price"].as_f64().unwrap() > 0.0, "{done}");
}

// ----------------------------------------------------------------- refusals

#[tokio::test]
async fn commit_is_refused_on_every_source_that_is_not_a_model_account() {
    let state_dir = demo::scratch_dir();
    let state = bare(&state_dir).await;
    let request = || {
        commit_request(json!({
            "legs": spread(1.0, 0.5), "new_trade_name": "T", "dry_run": true
        }))
    };
    // nothing loaded
    assert_eq!(
        slug(service::commit_model(&state, request()).await),
        "account-read-only"
    );

    // an imported CSV is read in place, and never written
    let tmp = tempfile::tempdir().unwrap();
    let csv = tmp.path().join("legs.csv");
    fs::copy(demo::demo_book_root().join("legs.csv"), &csv).unwrap();
    let before = fs::read(&csv).unwrap();
    service::set_trade_source(&state, SourceRequest::Csv { path: csv.clone() })
        .await
        .unwrap();
    assert_eq!(
        slug(service::commit_model(&state, request()).await),
        "account-read-only"
    );
    let mut real = request();
    real.dry_run = false;
    assert_eq!(
        slug(service::commit_model(&state, real).await),
        "account-read-only"
    );
    assert_eq!(fs::read(&csv).unwrap(), before);
    assert_eq!(
        wire(&service::trade_source(&state))["account"]["kind"],
        "import"
    );
    assert_eq!(
        wire(&service::trade_source(&state))["account"]["writable"],
        false
    );

    // the demo book is no account at all
    let demo_state = demo::demo_state().await;
    assert_eq!(
        slug(service::commit_model(&demo_state, request()).await),
        "account-read-only"
    );
    assert_eq!(
        wire(&service::trade_source(&demo_state))["account"],
        Value::Null
    );
}

#[tokio::test]
async fn a_bad_request_writes_nothing() {
    let state_dir = demo::scratch_dir();
    let state = bare(&state_dir).await;
    create(&state, "Lab").await;
    let file = account_file(&state_dir, "lab");
    let before = fs::read(&file).unwrap();
    let cases: Vec<(Value, &str)> = vec![
        (
            json!({ "legs": [], "new_trade_name": "T", "dry_run": false }),
            "invalid-commit",
        ),
        (
            json!({ "legs": spread(1.0, 0.5), "dry_run": false }),
            "invalid-commit", // name the new trade
        ),
        (
            json!({ "legs": spread(1.0, 0.5), "new_trade_name": "a|b", "dry_run": false }),
            "invalid-commit",
        ),
        (
            json!({ "legs": spread(1.0, 0.5), "new_trade_name": "=cmd", "dry_run": false }),
            "invalid-commit",
        ),
        (
            json!({ "legs": spread(1.0, 0.5), "trade_ids": ["nope"], "dry_run": false }),
            "not-found",
        ),
        (
            json!({ "legs": spread(-1.0, 0.5), "new_trade_name": "T", "dry_run": false }),
            "out-of-range",
        ),
        (
            json!({ "legs": spread(1.00001, 0.5), "new_trade_name": "T", "dry_run": false }),
            "out-of-range",
        ),
        (
            json!({ "legs": [
                { "contract": october(7500.0, "put"), "qty": 1, "price": 1.0 },
                { "contract": october(7500.0, "put"), "qty": 1, "price": 2.0 }],
                "new_trade_name": "T", "dry_run": false }),
            "invalid-commit",
        ),
        (
            // a given price beside an absent one is a conflict too (the
            // web mock follows the same rule)
            json!({ "legs": [
                { "contract": october(7500.0, "put"), "qty": 1, "price": 1.0 },
                { "contract": october(7500.0, "put"), "qty": 1 }],
                "new_trade_name": "T", "dry_run": false }),
            "invalid-commit",
        ),
        (
            json!({ "legs": [{ "contract": { "root": "SPX", "expiry": "2026-10-16",
                "settlement": "am", "strike": 7500.0, "right": "put", "multiplier": 10 },
                "qty": 1, "price": 1.0 }], "new_trade_name": "T", "dry_run": false }),
            "invalid-commit",
        ),
    ];
    for (body, want) in cases {
        let got = slug(service::commit_model(&state, commit_request(body.clone())).await);
        assert_eq!(got, want, "{body}");
    }
    assert_eq!(fs::read(&file).unwrap(), before);
    assert!(!accounts::backup_path(&state_dir, "lab").exists());
}

#[tokio::test]
async fn the_account_file_must_be_the_registered_regular_file() {
    let state_dir = demo::scratch_dir();
    let state = bare(&state_dir).await;
    create(&state, "Lab").await;
    let file = account_file(&state_dir, "lab");
    // swap the file for a symlink to another file
    let elsewhere = state_dir.join("elsewhere.csv");
    fs::write(
        &elsewhere,
        format!("{}\n", wingspan_core::commit::CANONICAL_HEADER),
    )
    .unwrap();
    fs::remove_file(&file).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&elsewhere, &file).unwrap();
        let refused = slug(
            service::commit_model(
                &state,
                commit_request(json!({
                    "legs": spread(1.0, 0.5), "new_trade_name": "T", "dry_run": false
                })),
            )
            .await,
        );
        assert_eq!(refused, "invalid-trade-source");
        assert_eq!(
            fs::read_to_string(&elsewhere).unwrap(),
            format!("{}\n", wingspan_core::commit::CANONICAL_HEADER)
        );
    }
}

// --------------------------------------------------------- the menu & switching

#[tokio::test]
async fn the_live_sheet_stays_listed_beside_model_accounts_and_recent_stays_clean() {
    let state_dir = demo::scratch_dir();
    // A sheet in `recent`, as an earlier import would have left it.
    let request = SourceRequest::Sheet {
        url: format!("https://docs.google.com/spreadsheets/d/{ID}/edit"),
        tab: Some("Legs".into()),
    };
    let entry = saved_source::entry_for(
        &request,
        "docs.google.com/…/1AbCdE…abcd · Legs".to_string(),
        Some("Legs".to_string()),
    );
    saved_source::write(&state_dir, &saved_source::Record::forgotten(vec![entry])).unwrap();
    let state = bare(&state_dir).await;

    create(&state, "Beta").await;
    create(&state, "alpha").await;
    let list = wire(&service::accounts(&state));
    let kinds: Vec<(String, String)> = list["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| {
            (
                a["kind"].as_str().unwrap().into(),
                a["id"].as_str().unwrap().into(),
            )
        })
        .collect();
    // live first, then models by name (case-insensitive)
    assert_eq!(kinds[0].0, "live", "{list}");
    assert_eq!(kinds[1].1, "alpha");
    assert_eq!(kinds[2].1, "beta");
    assert_eq!(list["active_id"], "alpha");
    assert_eq!(
        list["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|a| a["active"] == true)
            .count(),
        1
    );
    assert_eq!(list["default_fees"]["fee_per_contract"], 1.26);
    // masked: the spreadsheet id is nowhere in the answer
    assert!(!list.to_string().contains(ID), "{list}");
    assert_eq!(list["accounts"][0]["writable"], false);
    assert_eq!(list["accounts"][0]["fees"], Value::Null);

    // switching between model accounts never pushes the sheet off `recent`
    service::select_account(
        &state,
        serde_json::from_value(json!({ "id": "beta" })).unwrap(),
    )
    .await
    .unwrap();
    service::select_account(
        &state,
        serde_json::from_value(json!({ "id": "alpha" })).unwrap(),
    )
    .await
    .unwrap();
    let recent = saved_source::recent(&state_dir);
    assert_eq!(recent.len(), 1, "{recent:?}");
    assert_eq!(recent[0].kind, wingspan_app::source::SourceKind::Sheet);
    let on_disk: Value =
        serde_json::from_str(&fs::read_to_string(saved_source::path(&state_dir)).unwrap()).unwrap();
    assert!(
        !on_disk["recent"].to_string().contains("accounts/"),
        "{on_disk}"
    );
}

#[tokio::test]
async fn selecting_the_active_account_rereads_nothing_and_an_unknown_id_is_404() {
    let state_dir = demo::scratch_dir();
    let state = bare(&state_dir).await;
    create(&state, "Lab").await;
    let before = state.book();
    service::select_account(
        &state,
        serde_json::from_value(json!({ "id": "lab" })).unwrap(),
    )
    .await
    .unwrap();
    assert!(Arc::ptr_eq(&before, &state.book()));
    let missing = service::select_account(
        &state,
        serde_json::from_value(json!({ "id": "nope" })).unwrap(),
    )
    .await
    .expect_err("unknown");
    assert_eq!(missing.status(), 404);
    assert_eq!(missing.slug, "not-found");
}

#[tokio::test]
async fn an_import_is_listed_and_selectable_by_id_but_not_editable() {
    let state_dir = demo::scratch_dir();
    let state = bare(&state_dir).await;
    let tmp = tempfile::tempdir().unwrap();
    let csv = tmp.path().join("legs.csv");
    fs::copy(demo::demo_book_root().join("legs.csv"), &csv).unwrap();
    service::set_trade_source(&state, SourceRequest::Csv { path: csv.clone() })
        .await
        .unwrap();
    create(&state, "Lab").await;

    let list = wire(&service::accounts(&state));
    let import = list["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["kind"] == "import")
        .expect("the import stays listed");
    assert_eq!(import["name"], "legs.csv");
    let id = import["id"].as_str().unwrap().to_string();
    assert!(id.starts_with("csv:"));

    let patched = service::update_account(
        &state,
        serde_json::from_value(json!({ "id": id, "name": "x" })).unwrap(),
    );
    assert_eq!(slug(patched), "account-read-only");

    // back to the import in one click
    let back = wire(
        &service::select_account(&state, serde_json::from_value(json!({ "id": id })).unwrap())
            .await
            .unwrap(),
    );
    assert_eq!(back["account"]["kind"], "import");
    assert_eq!(back["open_trades"], 4);
}

#[tokio::test]
async fn names_and_fees_are_validated_and_updates_touch_only_the_registry() {
    let state_dir = demo::scratch_dir();
    let state = bare(&state_dir).await;
    create(&state, "Lab").await;
    for body in [
        json!({ "name": "lab" }),
        json!({ "name": "  " }),
        json!({ "name": "!!!" }),
        json!({ "name": "a\u{7}b" }),
    ] {
        assert_eq!(
            slug(service::create_account(&state, create_request(body)).await),
            "invalid-account-name"
        );
    }
    for fee in [-1.0, 100.5, 1.234] {
        assert_eq!(
            slug(
                service::create_account(
                    &state,
                    create_request(json!({ "name": "Fees", "fee_per_contract": fee }))
                )
                .await
            ),
            "out-of-range"
        );
    }
    let book = state.book();
    let updated = wire(
        &service::update_account(
            &state,
            serde_json::from_value(json!({
                "id": "lab", "name": "Lab II", "fee_per_contract": 1.0, "fee_per_contract_xsp": 0.5
            }))
            .unwrap(),
        )
        .unwrap(),
    );
    assert_eq!(updated["name"], "Lab II");
    assert_eq!(updated["id"], "lab");
    assert_eq!(updated["fees"]["fee_per_contract"], 1.0);
    assert_eq!(updated["fees"]["fee_per_contract_xsp"], 0.5);
    assert!(
        Arc::ptr_eq(&book, &state.book()),
        "an update re-read the book"
    );

    // the new fees apply to the next commit
    let done = wire(
        &service::commit_model(
            &state,
            commit_request(json!({
                "legs": [{ "contract": october(7500.0, "put"), "qty": 2, "price": 1.0 }],
                "new_trade_name": "T", "dry_run": true
            })),
        )
        .await
        .unwrap(),
    );
    assert_eq!(done["fees"], 2.0);

    create(&state, "Other").await;
    assert_eq!(
        slug(service::update_account(
            &state,
            serde_json::from_value(json!({ "id": "other", "name": "lab ii" })).unwrap()
        )),
        "invalid-account-name"
    );
    assert_eq!(
        slug(service::update_account(
            &state,
            serde_json::from_value(json!({ "id": "ghost" })).unwrap()
        )),
        "not-found"
    );
}

#[tokio::test]
async fn clear_forgets_the_pointer_but_never_an_account_file() {
    let state_dir = demo::scratch_dir();
    let state = bare(&state_dir).await;
    create(&state, "Lab").await;
    service::commit_model(
        &state,
        commit_request(json!({
            "legs": spread(2.0, 1.0), "new_trade_name": "T", "dry_run": false
        })),
    )
    .await
    .unwrap();
    let file = account_file(&state_dir, "lab");
    let bytes = fs::read(&file).unwrap();
    let registry = fs::read(accounts::registry_path(&state_dir)).unwrap();

    let cleared = wire(&service::clear_trade_source(&state).await.unwrap());
    assert_eq!(cleared["open_trades"], 0);
    assert_eq!(fs::read(&file).unwrap(), bytes);
    assert_eq!(
        fs::read(accounts::registry_path(&state_dir)).unwrap(),
        registry
    );
    assert!(accounts::backup_path(&state_dir, "lab").exists());
    // still one click away, and commit is refused meanwhile
    let list = wire(&service::accounts(&state));
    assert!(list["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["id"] == "lab"));
    assert_eq!(list["active_id"], Value::Null);
    assert_eq!(
        slug(
            service::commit_model(
                &state,
                commit_request(json!({
                    "legs": spread(2.0, 1.0), "new_trade_name": "U", "dry_run": false
                }))
            )
            .await
        ),
        "account-read-only"
    );
    let back = wire(
        &service::select_account(
            &state,
            serde_json::from_value(json!({ "id": "lab" })).unwrap(),
        )
        .await
        .unwrap(),
    );
    assert_eq!(back["open_trades"], 1);
}

#[tokio::test]
async fn the_desktop_gate_can_ask_whether_a_path_is_an_account_file() {
    let state_dir = demo::scratch_dir();
    let state = bare(&state_dir).await;
    create(&state, "Lab").await;
    assert!(state.is_account_file(&account_file(&state_dir, "lab")));
    assert!(!state.is_account_file(&account_file(&state_dir, "other")));
    assert!(!state.is_account_file(&accounts::backup_path(&state_dir, "lab")));
    assert!(!state.is_account_file(&state_dir.join("trade_source.json")));
}

#[tokio::test]
async fn a_model_account_keeps_its_book_across_a_restart() {
    let state_dir = demo::scratch_dir();
    {
        let state = bare(&state_dir).await;
        create(&state, "Lab").await;
        service::commit_model(
            &state,
            commit_request(json!({
                "legs": spread(2.0, 1.0), "new_trade_name": "T", "dry_run": false
            })),
        )
        .await
        .unwrap();
    }
    let again = bare(&state_dir).await;
    let source = wire(&service::trade_source(&again));
    assert_eq!(source["account"]["id"], "lab");
    assert_eq!(source["open_trades"], 1);
    assert_eq!(source["account"]["writable"], true);
}

#[tokio::test]
async fn a_config_csv_path_naming_a_model_file_is_a_read_only_import_until_selected() {
    // `[trades] csv_path` pointing at a model account's own file boots as a
    // `config` source. The DTO must not call that `writable` — Commit's gate
    // only accepts a file chosen as the source — and the model row must stay
    // selectable, so one click makes it the (writable) model account.
    let state_dir = demo::scratch_dir();
    {
        let state = bare(&state_dir).await;
        create(&state, "Lab").await;
        service::commit_model(
            &state,
            commit_request(json!({
                "legs": spread(2.0, 1.0), "new_trade_name": "T", "dry_run": false
            })),
        )
        .await
        .unwrap();
        service::clear_trade_source(&state).await.unwrap();
    }
    let file = account_file(&state_dir, "lab");
    let mut config: Config = demo::demo_config(state_dir.clone());
    config.trades.root = None;
    config.trades.csv_path = file.display().to_string();
    let state = AppState::build(
        config,
        AppOptions {
            source_override: None,
            ..demo::demo_options()
        },
    )
    .await
    .expect("the app builds");

    let source = wire(&service::trade_source(&state));
    assert_eq!(source["kind"], "config", "{source}");
    assert_eq!(source["open_trades"], 1);
    assert_eq!(source["account"]["kind"], "import", "{source}");
    assert_eq!(source["account"]["writable"], false, "{source}");
    let preview = || {
        commit_request(json!({
            "legs": spread(2.0, 1.0), "new_trade_name": "U", "dry_run": true
        }))
    };
    assert_eq!(
        slug(service::commit_model(&state, preview()).await),
        "account-read-only"
    );

    let list = wire(&service::accounts(&state));
    let rows = list["accounts"].as_array().unwrap();
    let lab = rows
        .iter()
        .find(|a| a["id"] == "lab")
        .expect("the model account stays listed");
    assert_eq!(lab["active"], false, "{list}");
    assert!(
        rows.iter()
            .filter(|a| a["writable"] == true)
            .all(|a| a["active"] == false),
        "{list}"
    );

    let back = wire(
        &service::select_account(
            &state,
            serde_json::from_value(json!({ "id": "lab" })).unwrap(),
        )
        .await
        .unwrap(),
    );
    assert_eq!(back["kind"], "csv", "{back}");
    assert_eq!(back["account"]["id"], "lab");
    assert_eq!(back["account"]["writable"], true);
    service::commit_model(&state, preview())
        .await
        .expect("a model account chosen as the source can commit");
}

#[tokio::test]
async fn the_xsp_fee_defaults_to_the_spx_default_not_to_a_given_spx_fee() {
    // Since 0.6.1 both built-in defaults are $1.26; an omitted XSP fee stays
    // that default even when the request gives its own SPX fee.
    let state_dir = demo::scratch_dir();
    let state = bare(&state_dir).await;
    let defaults = wire(&service::accounts(&state))["default_fees"].clone();
    assert_eq!(
        defaults,
        json!({
            "fee_per_contract": 1.26, "fee_per_contract_xsp": 1.26,
            "fee_per_contract_other": 0.65, "fee_per_share": 0.0
        })
    );
    let created = wire(
        &service::create_account(
            &state,
            create_request(json!({ "name": "Cheap", "fee_per_contract": 0.5 })),
        )
        .await
        .unwrap(),
    );
    assert_eq!(created["account"]["fees"]["fee_per_contract"], 0.5);
    assert_eq!(created["account"]["fees"]["fee_per_contract_xsp"], 1.26);
    assert_eq!(created["account"]["fees"]["fee_per_contract_other"], 0.65);
}
