//! What a socket adds to the accounts routes: the verbs, the status codes,
//! the `problem+json` refusals and the shapes on the wire. What the answers
//! *say* is tested in `wingspan-app`'s own accounts tests.

use std::path::Path;

use serde_json::{json, Value};
use wingspan_app::config::Config;
use wingspan_app::state::{AppOptions, AppState};
use wingspan_devserver::testing;

fn options() -> AppOptions {
    AppOptions {
        source_override: None,
        ..testing::demo_options()
    }
}

async fn server(state_dir: &Path) -> testing::ServerHandle {
    let mut config = Config::default();
    config.market.state_dir = Some(state_dir.to_path_buf());
    let state = AppState::build(config, options())
        .await
        .expect("the app builds");
    testing::spawn_server(state).await
}

async fn send(request: reqwest::RequestBuilder) -> (reqwest::StatusCode, Value) {
    let response = request.send().await.expect("request");
    let status = response.status();
    let text = response.text().await.expect("body");
    let value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    (status, value)
}

#[tokio::test]
async fn an_account_is_created_listed_renamed_and_committed_to() {
    let tmp = tempfile::tempdir().expect("a temp dir");
    let handle = server(tmp.path()).await;
    let client = reqwest::Client::new();

    let (status, listed) = send(client.get(handle.api("/accounts"))).await;
    assert_eq!(status, 200, "{listed}");
    assert_eq!(listed["accounts"], json!([]), "{listed}");
    assert_eq!(listed["default_fees"]["fee_per_contract"], 1.26);

    let (status, created) = send(
        client
            .post(handle.api("/accounts"))
            .json(&json!({ "name": "Paper", "fee_per_contract_xsp": 0.5 })),
    )
    .await;
    assert_eq!(status, 200, "{created}");
    assert_eq!(created["account"]["id"], "paper", "{created}");
    assert_eq!(created["account"]["kind"], "model", "{created}");
    assert_eq!(created["trade_source"]["account"]["writable"], true);
    assert!(tmp.path().join("accounts/paper.csv").is_file());

    // A duplicate is a problem, not a 500.
    let (status, dup) = send(
        client
            .post(handle.api("/accounts"))
            .json(&json!({ "name": "paper" })),
    )
    .await;
    assert_eq!(status, 422, "{dup}");
    assert!(dup["type"]
        .as_str()
        .unwrap()
        .ends_with("invalid-account-name"));

    let (status, updated) = send(
        client
            .patch(handle.api("/accounts"))
            .json(&json!({ "id": "paper", "name": "Paper two", "fee_per_contract": 2 })),
    )
    .await;
    assert_eq!(status, 200, "{updated}");
    assert_eq!(updated["name"], "Paper two", "{updated}");

    let (status, missing) = send(
        client
            .patch(handle.api("/accounts"))
            .json(&json!({ "id": "nope" })),
    )
    .await;
    assert_eq!(status, 404, "{missing}");

    let (status, active) = send(
        client
            .put(handle.api("/accounts/active"))
            .json(&json!({ "id": "paper" })),
    )
    .await;
    assert_eq!(status, 200, "{active}");
    assert_eq!(active["account"]["id"], "paper", "{active}");

    // Nothing to commit is refused as a problem; the file is untouched.
    let before = std::fs::read(tmp.path().join("accounts/paper.csv")).unwrap();
    let (status, refused) =
        send(client.post(handle.api("/model/commit")).json(
            &json!({ "legs": [], "trade_ids": [], "new_trade_name": null, "dry_run": false }),
        ))
        .await;
    assert_eq!(status, 422, "{refused}");
    assert_eq!(
        std::fs::read(tmp.path().join("accounts/paper.csv")).unwrap(),
        before
    );
}

#[tokio::test]
async fn commit_is_refused_when_no_model_account_is_active() {
    let tmp = tempfile::tempdir().expect("a temp dir");
    let handle = server(tmp.path()).await;
    let (status, body) = send(
        reqwest::Client::new()
            .post(handle.api("/model/commit"))
            .json(&json!({ "legs": [], "dry_run": true })),
    )
    .await;
    assert_eq!(status, 422, "{body}");
    assert!(
        body["type"]
            .as_str()
            .unwrap()
            .ends_with("account-read-only"),
        "{body}"
    );

    let (status, body) = send(
        reqwest::Client::new()
            .put(handle.api("/accounts/active"))
            .json(&json!({ "id": "ghost" })),
    )
    .await;
    assert_eq!(status, 404, "{body}");
}
