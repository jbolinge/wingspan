//! The `/api/v1` router and its handlers — `docs/IPC.md`, implemented.
//!
//! The one cross-cutting decision that lives here rather than in each
//! handler: **every error is problem+json.** Handlers return [`ApiResult`] —
//! `wingspan-app`'s own error wrapped in [`Problem`], because `IntoResponse`
//! is axum's and `ApiError` is not ours — and never `unwrap`; a body the
//! *extractor* refuses goes through [`json::Json`], so a malformed request
//! reads the same way to the SPA as a refused one.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use serde::Deserialize;

use wingspan_app::dto;
use wingspan_app::error::{ApiError, ErrorKind};
use wingspan_app::state::AppState;

pub mod json;
pub mod problem;
pub mod trade_source;

use json::Json as JsonBody;
use problem::{ApiResult, Problem};

/// The whole application: `/api/v1`, SSE, and the SPA underneath.
pub fn router(state: Arc<AppState>) -> Router {
    let api = Router::new()
        .route("/health", get(health))
        .route("/market/snapshot", get(market_snapshot))
        .route("/underlyings", get(underlyings))
        .route("/underlyings/active", put(set_underlying))
        .route("/underlying/stats", get(underlying_stats))
        .route("/trades", get(trades))
        .route("/trades/closed", get(trades_closed))
        .route(
            "/trades/source",
            get(trade_source::get)
                .put(trade_source::put)
                .delete(trade_source::delete),
        )
        .route("/trades/source/probe", post(trade_source::probe))
        .route("/portfolio", get(portfolio).post(portfolio_with_model))
        .route("/risk-graph", post(risk_graph))
        .route("/what-if", post(what_if))
        .route("/chain/expirations", get(chain_expirations))
        .route("/chain", post(option_chain))
        .route("/model/contracts", put(set_model_contracts))
        .route("/model/orders", post(model_orders))
        .route("/model/commit", post(commit_model))
        .route("/time", get(time_travel).put(set_time_travel))
        .route(
            "/accounts",
            get(accounts).post(create_account).patch(update_account),
        )
        // A model account named "Active" has the slug `active`: its DELETE
        // lands on this static route, which therefore deletes it too.
        .route(
            "/accounts/active",
            put(select_account).delete(delete_account_named_active),
        )
        .route("/accounts/{id}", delete(delete_account))
        .route("/reconciliation", get(reconciliation))
        .route("/warnings", get(warnings))
        .route("/config", get(config))
        .route("/reload", post(reload))
        .route("/events", get(crate::sse::events));

    Router::new()
        .nest("/api/v1", api)
        .fallback(crate::statics::handler)
        .with_state(state)
}

// ------------------------------------------------------------------ simple
//
// Every handler below is a wrapper: the work lives in [`wingspan_app::service`], as a
// plain function of the state, so a second front end can answer exactly the
// same request without a socket.

async fn health() -> Json<dto::HealthResponse> {
    Json(wingspan_app::service::health())
}

async fn market_snapshot(State(state): State<Arc<AppState>>) -> ApiResult<Json<dto::SnapshotDto>> {
    Ok(Json(wingspan_app::service::market_snapshot(&state)?))
}

async fn config(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(wingspan_app::service::config(&state))
}

async fn reload(State(state): State<Arc<AppState>>) -> ApiResult<Json<dto::ReloadResponse>> {
    // A folder reload used to be a blocking directory walk, worth its own
    // `spawn_blocking` off this runtime's quote-serving loop; a trade source
    // reload is a sheet fetch (or a local file read) over `await`, so the
    // service function is `async` now and there is nothing left to offload.
    Ok(Json(wingspan_app::service::reload(&state).await?))
}

async fn reconciliation(State(state): State<Arc<AppState>>) -> Json<dto::ReconciliationResponse> {
    Json(wingspan_app::service::reconciliation(&state))
}

async fn warnings(State(state): State<Arc<AppState>>) -> Json<dto::WarningsResponse> {
    Json(wingspan_app::service::warnings(&state))
}

// ------------------------------------------------------------- underlyings

/// `GET /underlyings` — the active symbol and the ones the book holds.
/// Never fails.
async fn underlyings(State(state): State<Arc<AppState>>) -> Json<dto::UnderlyingsResponse> {
    Json(wingspan_app::service::underlyings(&state))
}

/// `PUT /underlyings/active` — change the active symbol.
async fn set_underlying(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<dto::SetUnderlyingRequest>,
) -> ApiResult<Json<dto::UnderlyingsResponse>> {
    Ok(Json(
        wingspan_app::service::set_underlying(&state, request).await?,
    ))
}

/// `GET /underlying/stats[?underlying=XSP]` — the day range and 30-day vol of
/// the active underlying or a product of it.
async fn underlying_stats(
    State(state): State<Arc<AppState>>,
    Query(request): Query<dto::UnderlyingStatsRequest>,
) -> ApiResult<Json<dto::UnderlyingStats>> {
    Ok(Json(
        wingspan_app::service::underlying_stats(&state, request).await?,
    ))
}

// ------------------------------------------------------------------ trades

async fn trades(State(state): State<Arc<AppState>>) -> ApiResult<Json<dto::TradesResponse>> {
    Ok(Json(wingspan_app::service::trades(&state)?))
}

async fn trades_closed(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<dto::ClosedTradesResponse>> {
    Ok(Json(wingspan_app::service::trades_closed(&state)?))
}

#[derive(Debug, Clone, Default, Deserialize)]
struct PortfolioQuery {
    #[serde(default)]
    ids: String,
}

async fn portfolio(
    State(state): State<Arc<AppState>>,
    Query(query): Query<PortfolioQuery>,
) -> ApiResult<Json<dto::PortfolioStats>> {
    Ok(Json(wingspan_app::service::portfolio(
        &state,
        &parse_ids(&query.ids),
    )?))
}

/// `POST /portfolio` — the same answer with a body, which is the only way
/// to send `model_legs`. The SPA always uses this one in browser mode; the
/// `GET` above stays for anything that only has ids.
async fn portfolio_with_model(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<dto::PortfolioRequest>,
) -> ApiResult<Json<dto::PortfolioStats>> {
    Ok(Json(wingspan_app::service::portfolio_for(
        &state, &request,
    )?))
}

fn parse_ids(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

// -------------------------------------------------------------- risk graph

async fn risk_graph(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<dto::RiskGraphRequest>,
) -> ApiResult<Json<dto::RiskGraphResponse>> {
    Ok(Json(wingspan_app::service::risk_graph(&state, request)?))
}

async fn what_if(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<dto::WhatIfRequest>,
) -> ApiResult<Json<dto::WhatIfResponse>> {
    Ok(Json(wingspan_app::service::what_if(&state, request)?))
}

// ------------------------------------------------------------------- model
//
// Async in the service layer, not wrapped in `spawn_blocking` here: the
// chain fetch and the refresh `set_model_contracts` awaits are network round
// trips, and the CPU part (solving one expiry's IVs) is milliseconds.

async fn chain_expirations(
    State(state): State<Arc<AppState>>,
    Query(request): Query<dto::ChainExpirationsRequest>,
) -> ApiResult<Json<dto::ChainExpirationsResponse>> {
    Ok(Json(
        wingspan_app::service::chain_expirations(&state, request).await?,
    ))
}

async fn option_chain(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<dto::OptionChainRequest>,
) -> ApiResult<Json<dto::OptionChainResponse>> {
    Ok(Json(
        wingspan_app::service::option_chain(&state, request).await?,
    ))
}

async fn set_model_contracts(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<dto::SetModelContractsRequest>,
) -> ApiResult<Json<dto::SetModelContractsResponse>> {
    Ok(Json(
        wingspan_app::service::set_model_contracts(&state, request).await?,
    ))
}

/// `POST /model/orders` — the Model tab's legs as thinkorswim order lines.
/// Synchronous in the service layer: grouping a 64-leg ticket and valuing
/// it off the snapshot already in memory is microseconds, like `portfolio`.
async fn model_orders(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<dto::ModelOrdersRequest>,
) -> ApiResult<Json<dto::ModelOrdersResponse>> {
    Ok(Json(wingspan_app::service::model_orders(&state, &request)?))
}

// ---------------------------------------------------------------- accounts
//
// The account menu and the Model tab's Commit. No admission gate here, unlike
// the desktop: no route takes a path — Rust derives every file from an id or
// a display name, and a commit refuses unless the active source is a
// registered model account.

/// `GET /accounts` — the menu's rows. Never fails.
async fn accounts(State(state): State<Arc<AppState>>) -> Json<dto::AccountsResponse> {
    Json(wingspan_app::service::accounts(&state))
}

/// `PUT /accounts/active` — switch to an account by id.
async fn select_account(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<dto::SelectAccountRequest>,
) -> ApiResult<Json<dto::TradeSourceDto>> {
    Ok(Json(
        wingspan_app::service::select_account(&state, request).await?,
    ))
}

/// `POST /accounts` — create a model account.
async fn create_account(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<dto::CreateAccountRequest>,
) -> ApiResult<Json<dto::CreateAccountResponse>> {
    Ok(Json(
        wingspan_app::service::create_account(&state, request).await?,
    ))
}

/// `PATCH /accounts` — rename a model account or change its fees; the id is
/// in the body.
async fn update_account(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<dto::UpdateAccountRequest>,
) -> ApiResult<Json<dto::AccountDto>> {
    Ok(Json(wingspan_app::service::update_account(
        &state, request,
    )?))
}

/// `DELETE /accounts/{id}` — delete a model account (its registry entry, CSV
/// and `.bak`). The id is the path's one segment, so it never needs a body;
/// it is only ever looked up, never joined onto a path.
async fn delete_account(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<dto::DeleteAccountResponse>> {
    Ok(Json(
        wingspan_app::service::delete_account(&state, dto::DeleteAccountRequest { id }).await?,
    ))
}

/// `DELETE /accounts/active` — the account whose slug is `active` (the
/// static `PUT /accounts/active` route shadows `/accounts/{id}` for it).
async fn delete_account_named_active(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<dto::DeleteAccountResponse>> {
    Ok(Json(
        wingspan_app::service::delete_account(
            &state,
            dto::DeleteAccountRequest {
                id: "active".to_string(),
            },
        )
        .await?,
    ))
}

/// `GET /time` — the app clock (live or a past instant) and the step targets.
async fn time_travel(State(state): State<Arc<AppState>>) -> Json<dto::TimeTravel> {
    Json(wingspan_app::service::time_travel(&state))
}

/// `PUT /time` — move the app to another instant, or back to Live.
async fn set_time_travel(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<dto::TimeTravelRequest>,
) -> ApiResult<Json<dto::TimeTravel>> {
    Ok(Json(
        wingspan_app::service::set_time_travel(&state, request).await?,
    ))
}

/// `POST /model/commit` — write the modeled legs into the active model
/// account's CSV (or, with `dry_run`, only say what it would write).
async fn commit_model(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<dto::CommitModelRequest>,
) -> ApiResult<Json<dto::CommitModelResponse>> {
    Ok(Json(
        wingspan_app::service::commit_model(&state, request).await?,
    ))
}

/// 404 for an unknown API path, so a typo does not silently return the SPA.
pub fn api_not_found() -> Response {
    Problem::from(ApiError::new(
        ErrorKind::NotFound,
        "not-found",
        "no such API endpoint; see docs/IPC.md",
    ))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_split_trimmed_and_emptied() {
        assert_eq!(parse_ids(""), Vec::<String>::new());
        assert_eq!(parse_ids(" , "), Vec::<String>::new());
        assert_eq!(parse_ids("a, b,c"), ["a", "b", "c"]);
    }
}
