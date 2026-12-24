//! What a socket adds to the underlying routes: the verbs, the query string
//! and the `problem+json` refusals. What the answers *say* is tested in
//! `wingspan-app`'s own `underlying` tests.

use serde_json::{json, Value};
use wingspan_app::state::AppState;
use wingspan_app::{config::Config, demo};
use wingspan_devserver::testing;

async fn send(request: reqwest::RequestBuilder) -> (reqwest::StatusCode, Value) {
    let response = request.send().await.expect("request");
    let status = response.status();
    let text = response.text().await.expect("body");
    let value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    (status, value)
}

#[tokio::test]
async fn the_symbol_is_read_changed_and_refused() {
    let config: Config = demo::demo_config(demo::scratch_dir());
    let state = AppState::build(config, testing::demo_options())
        .await
        .expect("the app builds");
    let handle = testing::spawn_server(state).await;
    let client = reqwest::Client::new();
    let put = |body: Value| client.put(handle.api("/underlyings/active")).json(&body);

    let (status, body) = send(client.get(handle.api("/underlyings"))).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["active"], "SPX");
    assert_eq!(body["products"], json!(["SPX", "XSP"]));

    let xsp = handle.api("/chain/expirations?underlying=XSP");
    let (status, body) = send(client.get(&xsp)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["underlying"], "XSP");

    let stats = handle.api("/underlying/stats?underlying=XSP");
    let (status, body) = send(client.get(&stats)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["underlying"], "XSP");
    assert!(body["high"].is_number() && body["iv"].is_number(), "{body}");

    let (status, body) = send(put(json!({ "symbol": "ACME" }))).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["active"], "ACME");
    let (_, body) = send(client.get(handle.api("/chain/expirations"))).await;
    assert_eq!(body["underlying"], "ACME");
    let (status, body) = send(client.get(&xsp)).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["detail"], "a chain must be on ACME, not XSP");
    let (_, body) = send(client.get(handle.api("/underlying/stats"))).await;
    assert_eq!(body["underlying"], "ACME");
    let (status, body) = send(client.get(&stats)).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["detail"], "a quote must be on ACME, not XSP");

    for (symbol, status, slug) in [
        ("ZZZZ", 422, "underlying-unavailable"),
        ("VIX", 400, "bad-request"),
    ] {
        let (got, body) = send(put(json!({ "symbol": symbol }))).await;
        assert_eq!(got, status, "{body}");
        assert!(body["type"].as_str().unwrap().ends_with(slug), "{body}");
    }
    let (status, _) = send(put(json!({}))).await;
    assert_eq!(status, 422, "no symbol");
    let (_, body) = send(client.get(handle.api("/underlyings"))).await;
    assert_eq!(body["active"], "ACME", "a refusal changes nothing");
}
