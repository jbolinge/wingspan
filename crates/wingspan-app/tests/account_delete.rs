//! `delete_account` (since 0.6.1), end to end at the service level: only a
//! model account is ever deleted — its registry entry first, then its CSV and
//! `.bak` — and deleting the active one leaves the app exactly where Clear
//! would, never on some other account. Every other id is refused the way
//! `update_account` refuses it, and nothing of the user's is touched.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};
use wingspan_app::config::Config;
use wingspan_app::source::{SourceKind, SourceRequest};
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

async fn create(state: &Arc<AppState>, name: &str) -> dto::CreateAccountResponse {
    service::create_account(
        state,
        serde_json::from_value(json!({ "name": name })).unwrap(),
    )
    .await
    .expect("an account")
}

async fn delete(
    state: &Arc<AppState>,
    id: &str,
) -> Result<dto::DeleteAccountResponse, wingspan_app::error::ApiError> {
    service::delete_account(state, serde_json::from_value(json!({ "id": id })).unwrap()).await
}

fn ids(list: &Value) -> Vec<String> {
    list["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap().to_string())
        .collect()
}

/// Open one put spread in the active model account and close nothing, so
/// both the CSV and its `.bak` exist.
async fn commit_something(state: &Arc<AppState>) {
    let october = |strike: f64| {
        json!({
            "underlying": "SPX", "root": "SPX", "expiry": "2026-10-16",
            "settlement": "am", "strike": strike, "right": "put", "multiplier": 100
        })
    };
    service::commit_model(
        state,
        serde_json::from_value(json!({
            "legs": [
                { "contract": october(7500.0), "qty": -1, "price": 2.0 },
                { "contract": october(7400.0), "qty": 1, "price": 1.0 },
            ],
            "new_trade_name": "T", "dry_run": false
        }))
        .unwrap(),
    )
    .await
    .expect("a commit");
}

#[tokio::test]
async fn deleting_the_active_model_account_behaves_exactly_as_clear() {
    let state_dir = demo::scratch_dir();
    let state = bare(&state_dir).await;
    create(&state, "Other").await;
    create(&state, "Lab").await;
    commit_something(&state).await;
    let file = accounts::file_path(&state_dir, "lab");
    let backup = accounts::backup_path(&state_dir, "lab");
    assert!(file.is_file() && backup.is_file());
    let other = fs::read(accounts::file_path(&state_dir, "other")).unwrap();
    let mut events = state.subscribe();

    let done = wire(&delete(&state, "lab").await.expect("deleted"));
    assert_eq!(done["deleted"], json!({ "id": "lab", "name": "Lab" }));
    // Clear's answer: nothing configured, so an empty book — and not the
    // other model account, which is still one click away.
    assert_eq!(done["trade_source"]["kind"], "empty", "{done}");
    assert_eq!(done["trade_source"]["account"], Value::Null, "{done}");
    assert_eq!(done["trade_source"]["open_trades"], 0);
    assert_eq!(wire(&service::trade_source(&state)), done["trade_source"]);

    assert!(!file.exists(), "the CSV is gone");
    assert!(!backup.exists(), "the .bak is gone");
    assert!(accounts::dir(&state_dir).is_dir(), "the folder stays");
    assert_eq!(
        fs::read(accounts::file_path(&state_dir, "other")).unwrap(),
        other,
        "another account's file is untouched"
    );
    let registry = accounts::read(&state_dir).unwrap();
    assert_eq!(registry.accounts.len(), 1);
    assert_eq!(registry.accounts[0].id, "other");

    // The pointer is forgotten, so a restart does not try the deleted file.
    assert_eq!(saved_source::read(&state_dir).unwrap(), None);
    let on_disk = fs::read_to_string(saved_source::path(&state_dir)).unwrap();
    assert!(!on_disk.contains("lab.csv"), "{on_disk}");

    let list = wire(&service::accounts(&state));
    assert_eq!(ids(&list), vec!["other".to_string()], "{list}");
    assert_eq!(list["active_id"], Value::Null);

    let mut saw = false;
    while let Ok(ServerEvent::TradesChanged { reason }) = events.try_recv() {
        saw |= reason == TradesChangedReason::Reload;
    }
    assert!(saw, "no trades_changed {{reload}}");

    // Once gone it is gone: 404, as for any id the list does not hold.
    let again = delete(&state, "lab").await.expect_err("already deleted");
    assert_eq!((again.status(), again.slug), (404, "not-found"));
    // And a new account may take the name again.
    create(&state, "Lab").await;

    let restarted = bare(&state_dir).await;
    assert_eq!(service::trade_source(&restarted).kind, SourceKind::Csv);
}

#[tokio::test]
async fn deleting_an_inactive_model_account_leaves_the_active_source_alone() {
    let state_dir = demo::scratch_dir();
    let state = bare(&state_dir).await;
    create(&state, "Lab").await;
    commit_something(&state).await;
    create(&state, "Scratch").await; // now active
    let book = state.book();
    let source = wire(&service::trade_source(&state));
    let mut events = state.subscribe();

    let done = wire(&delete(&state, "lab").await.expect("deleted"));
    assert_eq!(done["deleted"]["id"], "lab");
    assert_eq!(
        done["trade_source"], source,
        "the active source is unchanged"
    );
    assert!(Arc::ptr_eq(&book, &state.book()), "nothing was re-read");
    assert!(
        events.try_recv().is_err(),
        "no event for an inactive delete"
    );
    assert!(!accounts::file_path(&state_dir, "lab").exists());
    assert!(!accounts::backup_path(&state_dir, "lab").exists());
    assert!(accounts::file_path(&state_dir, "scratch").is_file());
    let list = wire(&service::accounts(&state));
    assert_eq!(ids(&list), vec!["scratch".to_string()]);
    assert_eq!(list["active_id"], "scratch");
}

#[tokio::test]
async fn a_stale_recent_entry_and_pointer_naming_the_file_are_pruned() {
    // 0.6.0 never wrote a model file into `recent`, but a hand-edited (or
    // older) trade_source.json might: the delete prunes it either way.
    let state_dir = demo::scratch_dir();
    let state = bare(&state_dir).await;
    create(&state, "Lab").await;
    create(&state, "Scratch").await;
    let lab = accounts::file_path(&state_dir, "lab");
    let sheet = SourceRequest::Sheet {
        url: format!("https://docs.google.com/spreadsheets/d/{ID}/edit"),
        tab: Some("Legs".into()),
    };
    let mut record = saved_source::read_record(&state_dir).unwrap().unwrap();
    record.recent = vec![
        saved_source::entry_for(
            &SourceRequest::Csv { path: lab.clone() },
            lab.display().to_string(),
            None,
        ),
        saved_source::entry_for(
            &sheet,
            "docs.google.com/…/1AbCdE…abcd · Legs".to_string(),
            Some("Legs".into()),
        ),
    ];
    saved_source::write(&state_dir, &record).unwrap();

    delete(&state, "lab").await.expect("deleted");
    let after = saved_source::read_record(&state_dir).unwrap().unwrap();
    assert_eq!(after.recent.len(), 1, "{after:?}");
    assert_eq!(after.recent[0].kind, SourceKind::Sheet);
    assert_eq!(
        after.source,
        Some(SourceRequest::Csv {
            path: accounts::file_path(&state_dir, "scratch")
        }),
        "the active pointer is kept"
    );
}

#[tokio::test]
async fn a_registered_account_whose_file_is_gone_still_boots_lists_and_deletes() {
    let state_dir = demo::scratch_dir();
    {
        let state = bare(&state_dir).await;
        create(&state, "Lab").await;
        create(&state, "Gone").await; // active, and the pointer names it
    }
    // The file disappears behind Wingspan's back.
    fs::remove_file(accounts::file_path(&state_dir, "gone")).unwrap();

    // Boot does not trip over it: the account is still the active one,
    // served from the trade-source cache and marked stale.
    let state = bare(&state_dir).await;
    let source = wire(&service::trade_source(&state));
    assert_eq!(source["open_trades"], 0, "{source}");
    assert_eq!(source["account"]["id"], "gone", "{source}");
    let list = wire(&service::accounts(&state));
    assert!(ids(&list).contains(&"gone".to_string()), "{list}");
    assert!(ids(&list).contains(&"lab".to_string()), "{list}");

    // Deleting it is the remedy: a missing file is no error, and the app
    // falls back exactly as Clear would.
    let done = wire(
        &delete(&state, "gone")
            .await
            .expect("a missing file is no error"),
    );
    assert_eq!(done["deleted"]["id"], "gone");
    assert_eq!(done["trade_source"]["kind"], "empty", "{done}");
    assert_eq!(
        ids(&wire(&service::accounts(&state))),
        vec!["lab".to_string()]
    );
    assert!(accounts::file_path(&state_dir, "lab").is_file());

    // and the next boot is clean
    let again = bare(&state_dir).await;
    assert_eq!(service::trade_source(&again).kind, SourceKind::Empty);
}

#[tokio::test]
async fn only_model_accounts_are_deleted_and_refusals_match_update_account() {
    let state_dir = demo::scratch_dir();
    // A live sheet in `recent`, as an earlier import would have left it.
    let sheet = SourceRequest::Sheet {
        url: format!("https://docs.google.com/spreadsheets/d/{ID}/edit"),
        tab: Some("Legs".into()),
    };
    saved_source::write(
        &state_dir,
        &saved_source::Record::forgotten(vec![saved_source::entry_for(
            &sheet,
            "docs.google.com/…/1AbCdE…abcd · Legs".to_string(),
            Some("Legs".into()),
        )]),
    )
    .unwrap();
    let state = bare(&state_dir).await;
    let tmp = tempfile::tempdir().unwrap();
    let csv = tmp.path().join("legs.csv");
    fs::copy(demo::demo_book_root().join("legs.csv"), &csv).unwrap();
    let user_bytes = fs::read(&csv).unwrap();
    service::set_trade_source(&state, SourceRequest::Csv { path: csv.clone() })
        .await
        .unwrap();
    create(&state, "Lab").await;

    let list = wire(&service::accounts(&state));
    let others: Vec<String> = list["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["kind"] != "model")
        .map(|a| a["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(others.len(), 2, "a live and an import row: {list}");
    for id in others
        .iter()
        .map(String::as_str)
        .chain(["nope", "../lab", ""])
    {
        let refused = delete(&state, id).await.expect_err("refused");
        let updated =
            service::update_account(&state, serde_json::from_value(json!({ "id": id })).unwrap())
                .expect_err("refused");
        assert_eq!(
            (refused.status(), refused.slug),
            (updated.status(), updated.slug),
            "{id}"
        );
    }
    assert_eq!(
        delete(&state, &others[0]).await.unwrap_err().slug,
        "account-read-only"
    );
    assert_eq!(delete(&state, "nope").await.unwrap_err().slug, "not-found");
    // nothing of the user's was touched, and the model account is still there
    assert_eq!(fs::read(&csv).unwrap(), user_bytes);
    assert!(accounts::file_path(&state_dir, "lab").is_file());
    assert_eq!(accounts::read(&state_dir).unwrap().accounts.len(), 1);
}

#[tokio::test]
async fn the_demo_book_has_no_account_to_delete() {
    let state = demo::demo_state().await;
    assert_eq!(wire(&service::accounts(&state))["active_id"], Value::Null);
    let err = delete(&state, "demo").await.expect_err("no such account");
    assert_eq!((err.status(), err.slug), (404, "not-found"));
}

#[tokio::test]
async fn a_model_file_the_configuration_reads_is_never_deleted() {
    // `[trades] csv_path` naming a model account's own file: the config
    // source is an import (refused as such), and the model row itself is
    // refused too, since deleting it would pull the configured book away.
    let state_dir = demo::scratch_dir();
    {
        let state = bare(&state_dir).await;
        create(&state, "Lab").await;
        commit_something(&state).await;
        service::clear_trade_source(&state).await.unwrap();
    }
    let file = accounts::file_path(&state_dir, "lab");
    let bytes = fs::read(&file).unwrap();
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
    let active = wire(&service::trade_source(&state));
    assert_eq!(active["kind"], "config", "{active}");
    let config_id = active["account"]["id"].as_str().unwrap().to_string();

    for id in [config_id.as_str(), "lab"] {
        let err = delete(&state, id).await.expect_err("refused");
        assert_eq!(err.slug, "account-read-only", "{id}: {err:?}");
    }
    assert!(delete(&state, "lab")
        .await
        .unwrap_err()
        .detail
        .contains("[trades] csv_path"));
    assert_eq!(fs::read(&file).unwrap(), bytes);
    assert_eq!(accounts::read(&state_dir).unwrap().accounts.len(), 1);
}
