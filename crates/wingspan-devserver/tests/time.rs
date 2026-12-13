//! What a socket adds to the time-travel routes: the verbs, the status
//! codes and the `problem+json` refusals. What the answers *say* is tested in
//! `wingspan-app`'s own `time_travel` tests.

use serde_json::{json, Value};
use wingspan_app::config::Config;
use wingspan_app::state::AppState;
use wingspan_devserver::testing;

async fn send(request: reqwest::RequestBuilder) -> (reqwest::StatusCode, Value) {
    let response = request.send().await.expect("request");
    let status = response.status();
    let text = response.text().await.expect("body");
    let value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    (status, value)
}

async fn demo_server() -> testing::ServerHandle {
    let state = AppState::build(Config::default(), testing::demo_options())
        .await
        .expect("the app builds");
    testing::spawn_server(state).await
}

#[tokio::test]
async fn the_clock_is_read_moved_and_returned_to_live() {
    let handle = demo_server().await;
    let client = reqwest::Client::new();

    let (status, body) = send(client.get(handle.api("/time"))).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["available"], true, "{body}");
    assert_eq!(body["live"], true, "{body}");
    assert_eq!(body["steps"]["plus_1d"], Value::Null, "{body}");

    let (status, body) = send(
        client
            .put(handle.api("/time"))
            .json(&json!({ "date": "2026-08-25", "time": "10:00" })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["live"], false, "{body}");
    assert_eq!(body["date"], "2026-08-25", "{body}");

    let (status, body) = send(client.get(handle.api("/time"))).await;
    assert_eq!(status, 200);
    assert_eq!(body["live"], false, "{body}");

    let (status, body) = send(
        client
            .put(handle.api("/time"))
            .json(&json!({ "live": true })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["live"], true, "{body}");
}

#[tokio::test]
async fn refusals_are_problems() {
    let handle = demo_server().await;
    let client = reqwest::Client::new();

    // Not exactly one of the four.
    let (status, body) = send(client.put(handle.api("/time")).json(&json!({}))).await;
    assert_eq!(status, 400, "{body}");
    assert!(body["type"].as_str().unwrap().ends_with("bad-request"));

    // The future, and a step forward from Live.
    let (status, body) = send(
        client
            .put(handle.api("/time"))
            .json(&json!({ "step": "+1d" })),
    )
    .await;
    assert_eq!(status, 422, "{body}");
    assert!(body["type"].as_str().unwrap().ends_with("out-of-range"));

    // A Saturday: the market was closed.
    let (status, body) = send(
        client
            .put(handle.api("/time"))
            .json(&json!({ "date": "2026-08-22" })),
    )
    .await;
    assert_eq!(status, 422, "{body}");
}
