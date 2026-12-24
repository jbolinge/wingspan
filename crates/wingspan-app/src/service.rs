//! Every request the API answers, as plain functions of `&AppState` — no
//! transport. The Tauri commands in `web/src-tauri/src/commands.rs` are the
//! shipped wrappers over these; the devserver's `api.rs` is the dev-only one.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::prelude::FromPrimitive;
use rust_decimal::Decimal;
use wingspan_core::contract::{
    group_of, index_proxy, is_index, products_of, settlement_for_root, underlying_of_root,
    unit_noun, weekly_root, Instrument, OptionContract, Right, Settlement,
};
use wingspan_core::order::Side;
use wingspan_core::tos_format::{self, StockOrder};
use wingspan_core::warning::WarningView;
use wingspan_marketdata::ChainExpiry;
use wingspan_pricing::position::{Position, PositionLeg, UnitLeg};
use wingspan_pricing::risk_graph::{self, GraphDate, RiskGraphSpec};
use wingspan_pricing::surface::constant_maturity_iv;
use wingspan_pricing::{PricingWarning, Valuation};

use crate::dto;
use crate::error::{ApiError, ApiResult, ErrorKind};
use crate::source::{SourceError, SourceRef, SourceRequest};
use crate::state::{
    AppState, BookState, CommitDone, CommitJob, JobLeg, PricedMarket, TradesChangedReason,
};
use crate::VERSION;

/// The most price points a graph will draw. A chart is a couple of thousand
/// pixels wide at most, and every point costs one `f64` per line *per trade* —
/// an unbounded `points` is an out-of-memory kill dressed as a request.
pub const MAX_POINTS: usize = 2001;
/// The most `dates` a graph will draw: a legend a human can read, and the
/// multiplier on every one of those curves.
pub const MAX_DATES: usize = 32;
/// How far a `T+n` line or a what-if date may sit from today (~55 years) —
/// past every listed expiry, and nowhere near where chrono's `DateTime +
/// TimeDelta` overflows and panics.
pub const MAX_DAY_OFFSET: i64 = 20_000;

// ------------------------------------------------------------------ simple

/// `ready` is `true` unconditionally: this function is only reachable once
/// [`AppState`] exists, so anything that can ask has already been answered.
#[must_use]
pub fn health() -> dto::HealthResponse {
    dto::HealthResponse {
        status: "ok",
        version: VERSION,
        ready: true,
    }
}

pub fn market_snapshot(state: &AppState) -> ApiResult<dto::SnapshotDto> {
    // Behind the switch gate: a client told of a switch must not read the
    // snapshot being left.
    let _settled = state.settled_book();
    let snapshot = state
        .snapshot()
        .ok_or_else(|| ApiError::no_market("no market snapshot yet"))?;
    Ok(dto::SnapshotDto::of(
        &snapshot,
        state.market.market_open(),
        state.market.in_history(),
    )
    .with_greeks_mode(state.greeks_mode()))
}

// --------------------------------------------------- the active underlying

/// `underlyings`: the active group, its products, and every group the book
/// holds. Reads the book only, so it answers with no market at all.
#[must_use]
pub fn underlyings(state: &AppState) -> dto::UnderlyingsResponse {
    let book = state.settled_book();
    let active = book.underlying.clone();
    dto::UnderlyingsResponse {
        products: products_of(&active),
        note: (!is_index(&active)).then(|| {
            format!(
                "{active} options are American-style. Wingspan prices them as European, so \
                 early exercise and dividends are only approximated; an expired leg is settled \
                 in cash at its intrinsic value, and assignment into stock is not modeled."
            )
        }),
        underlyings: book
            .underlyings()
            .into_iter()
            .map(|group| dto::BookUnderlyingDto {
                symbol: group.symbol,
                open_trades: group.open,
                closed_trades: group.closed,
            })
            .collect(),
        recent: state.recent_underlyings(),
        active,
    }
}

/// `set_underlying`: make another symbol the active one and answer the new
/// [`underlyings`]. See [`AppState::set_underlying`] for what is refused; a
/// refusal changes nothing.
pub async fn set_underlying(
    state: &AppState,
    request: dto::SetUnderlyingRequest,
) -> ApiResult<dto::UnderlyingsResponse> {
    state.set_underlying(&request.symbol).await?;
    Ok(underlyings(state))
}

// ------------------------------------------------------------- time travel

/// `time_travel`: the app's clock — live or the selected past instant — and
/// where each step button would land. Never fails.
#[must_use]
pub fn time_travel(state: &AppState) -> dto::TimeTravel {
    crate::travel::describe(state)
}

/// `set_time_travel`: move the app to another instant (or back to Live) and
/// answer the new [`time_travel`].
///
/// 400 `bad-request` for a request that is not exactly one of `live`, `at`,
/// `step`, `date`; 422 `history-unavailable` when no provider can serve the
/// past; 422 `out-of-range` for the future or a day the market was shut; 422
/// `no-history` when the provider has nothing for that instant. Every
/// refusal leaves the app exactly where it was ([`AppState::set_time`]).
pub async fn set_time_travel(
    state: &AppState,
    request: dto::TimeTravelRequest,
) -> ApiResult<dto::TimeTravel> {
    state
        .set_time_by(|state| crate::travel::target_of(state, &request))
        .await?;
    Ok(crate::travel::describe(state))
}

#[must_use]
pub fn config(state: &AppState) -> serde_json::Value {
    let mut value = state.config.redacted();
    if let Some(object) = value.as_object_mut() {
        // One load, so the source and the book valued against it are the
        // same publish's — never a new source beside the previous book's
        // date.
        let published = state.published();
        let source = &published.source;
        object.insert(
            "resolved".into(),
            serde_json::json!({
                "source": {
                    "kind": source.kind,
                    "label": source.label(),
                    "tab": source.tab(),
                    "fetched_at": source.fetched_at,
                    "stale": source.stale,
                },
                "state_dir": state.config.market.resolved_state_dir(),
                "valuation_date": published.book.book.valuation_date,
                "demo": state.options.demo,
                "version": VERSION,
                "provider_notes": state.notes(),
            }),
        );
    }
    value
}

/// Re-fetch the sheet (or re-read the CSV file) and re-assemble the book
/// now. Async: a sheet reload is a network round trip, not a local file
/// read, so it can no longer run on a blocking-only caller.
///
/// A failed reload leaves the previous book on screen — see
/// [`AppState::reload`] — and answers one of `source_problem`'s slugs.
pub async fn reload(state: &AppState) -> ApiResult<dto::ReloadResponse> {
    let trades = state
        .reload(TradesChangedReason::Reload)
        .await
        .map_err(|e| source_problem(&e))?;
    Ok(dto::ReloadResponse {
        reloaded: true,
        trades,
    })
}

/// A Legs book has no account statement behind it — [`Reconciliation`]
/// answers its own default (empty `rows`) for one — so this fills in the
/// honest sentence the empty table would otherwise leave unexplained.
///
/// One [`AppState::published`] load, so the source named in `source_note`
/// and the reconciliation it describes are the same publish's.
///
/// Sheet or file is decided on the **reference**, never on `kind`: a
/// deployer's `[trades] sheet_url` is published as `SourceKind::Config`
/// (`state::resolve_config_default`), so a `kind == Sheet` test would tell
/// that user their Google Sheet was "imported from a Legs CSV file".
#[must_use]
pub fn reconciliation(state: &AppState) -> dto::ReconciliationResponse {
    let published = state.published();
    let source_note = published.book.book.origin.legs().map(|_| {
        if matches!(published.source.reference(), Some(SourceRef::Sheet { .. })) {
            dto::SHEET_SOURCE_NOTE
        } else {
            dto::CSV_SOURCE_NOTE
        }
        .to_string()
    });
    dto::ReconciliationResponse::of(&published.book.book.reconciliation, source_note)
}

#[must_use]
pub fn warnings(state: &AppState) -> dto::WarningsResponse {
    let (book, priced) = state.view();
    dto::WarningsResponse {
        warnings: collect_warnings(&book, priced.ok().as_deref()),
    }
}

/// Book warnings first (parsing, matching, reconciliation), then the model's
/// (the snapshot's solve-time warnings, then how each held contract is priced:
/// missing quotes, fallback and interpolated vols) — the order the Data Health
/// tab shows them.
///
/// The book and the market come from the caller so that a count and the trades
/// it describes are always the same pair: loading them again here let a reload
/// land in between and count a book the client was never shown.
#[must_use]
pub fn collect_warnings(book: &BookState, priced: Option<&PricedMarket>) -> Vec<WarningView> {
    let mut out: Vec<WarningView> = book
        .book
        .warnings
        .iter()
        .map(wingspan_core::Warning::view)
        .collect();
    if let Some(priced) = priced {
        // A warning on the SPXW proxy an XSP leg is priced through is listed
        // under the XSP contract the user holds (`… (via SPXW…)`); the
        // proxy's own entry stays only when the book holds that SPXW contract
        // too, or no XSP leg asked for it (an ATM calibration pair, say). The
        // proxy of a leg priced off its own quote is a spare: nothing uses
        // it, so nothing is said about it.
        let proxied: Vec<&OptionContract> =
            book.contracts.iter().filter(|c| c.is_proxied()).collect();
        for warning in &priced.market.warnings {
            let via = dto::leg_pricing_warnings(priced, warning, proxied.iter().copied());
            let direct = dto::pricing_warning(warning);
            let held_directly = direct
                .contract
                .as_deref()
                .is_some_and(|code| book.contracts.iter().any(|c| c.to_tos_code() == code));
            let spare = !held_directly
                && via.is_empty()
                && direct.contract.as_deref().is_some_and(|code| {
                    proxied
                        .iter()
                        .any(|c| c.proxy_contract().to_tos_code() == code)
                });
            if spare {
                continue;
            }
            let views = if via.is_empty() || held_directly {
                std::iter::once(direct).chain(via).collect()
            } else {
                via
            };
            for view in views {
                if !out.contains(&view) {
                    out.push(view);
                }
            }
        }
        // Once per held contract however many trades hold it (no trade_id:
        // the rows carry their own copies).
        for view in dto::held_leg_warnings(priced, book.contracts.iter()) {
            if !out.contains(&view) {
                out.push(view);
            }
        }
    }
    out
}

// ------------------------------------------------------------------ trades

pub fn trades(state: &AppState) -> ApiResult<dto::TradesResponse> {
    let (book, priced) = state.view();
    let priced = priced?;
    let today = book.book.valuation_date;

    let open: Vec<_> = book
        .active_open()
        .filter_map(|a| book.positions.get(&a.trade.id).map(|p| (a, p)))
        .collect();
    let positions: Vec<_> = open.iter().map(|(_, p)| (*p).clone()).collect();
    // Every row is measured against the reference the table header prints
    // (portfolio_all's), so the W.V column adds up to portfolio_all.
    let reference_dte = dto::vega_reference_dte(&positions, &priced, &state.params);

    let mut dtos = Vec::with_capacity(open.len());
    let mut ids = Vec::with_capacity(open.len());
    for (assembled, position) in open {
        dtos.push(dto::trade_dto(
            assembled,
            position,
            &priced,
            &state.params,
            reference_dte,
            today,
        ));
        ids.push(assembled.trade.id.clone());
    }

    Ok(dto::TradesResponse {
        as_of: priced.snapshot.as_of,
        underlying: book.underlying.clone(),
        trades: dtos,
        portfolio_all: dto::portfolio_stats(&book, &ids, &positions, &priced, &state.params, today),
        warning_count: collect_warnings(&book, Some(&priced)).len(),
    })
}

/// A closed trade that still holds an open leg or units — the `closed_trade_has_open_legs`
/// warning — is the one closed trade whose numbers a quote can still move.
fn still_holds_something(book: &BookState, id: &str) -> bool {
    book.positions
        .get(id)
        .is_some_and(|p| !p.legs.is_empty() || !p.units.is_empty())
}

pub fn trades_closed(state: &AppState) -> ApiResult<dto::ClosedTradesResponse> {
    let (book, priced) = state.view();
    let today = book.book.valuation_date;
    // A closed trade's P&L is banked, so the history is answerable on a first
    // run with no network and no cached snapshot. 503 stays for the routes a
    // valuation is genuinely required by — and for the rare closed trade that
    // still holds a leg, whose value a quote would still move.
    let priced = match priced {
        Ok(priced) => Some(priced),
        Err(err) => {
            if book
                .active_closed()
                .any(|a| still_holds_something(&book, &a.trade.id))
            {
                return Err(err);
            }
            None
        }
    };
    // The rows share the closed set's reference, as the open table's do.
    let reference_dte = priced.as_deref().map(|priced| {
        let positions: Vec<_> = book
            .active_closed()
            .filter_map(|a| book.positions.get(&a.trade.id).cloned())
            .collect();
        dto::vega_reference_dte(&positions, priced, &state.params)
    });
    let trades: Vec<dto::TradeDto> = book
        .active_closed()
        .filter_map(|assembled| {
            let (Some(priced), Some(reference_dte)) = (priced.as_deref(), reference_dte) else {
                return Some(dto::banked_trade_dto(assembled));
            };
            let position = book.positions.get(&assembled.trade.id)?;
            Some(dto::trade_dto(
                assembled,
                position,
                priced,
                &state.params,
                reference_dte,
                today,
            ))
        })
        .map(|mut trade| {
            // A closed trade's P&L is banked; nothing about it is stale.
            trade.staleness_secs = None;
            trade.staleness_partial = false;
            trade
        })
        .collect();
    Ok(dto::ClosedTradesResponse {
        underlying: book.underlying.clone(),
        totals: dto::closed_totals(&trades),
        trades,
    })
}

/// `PortfolioStats` for exactly these trades — the devserver's `GET
/// /portfolio?ids=` and every caller with no model legs to add. A thin
/// wrapper over [`portfolio_for`].
pub fn portfolio(state: &AppState, ids: &[String]) -> ApiResult<dto::PortfolioStats> {
    portfolio_for(
        state,
        &dto::PortfolioRequest {
            ids: ids.to_vec(),
            ..dto::PortfolioRequest::default()
        },
    )
}

/// `PortfolioStats` for the selected trades plus the Model tab's legs.
///
/// Empty `ids` with no model is the empty set (unlike `risk_graph`), and
/// `ids: []` with model legs is the model alone — the rule
/// [`positions_with_model`] gives all three model-aware commands. The model adds its greeks and weighted
/// vega — the reference is resolved over the trades *and* the model legs,
/// exactly as the risk graph's `t0_greeks` resolves it, so the header and the
/// strip agree — but nothing to `pnl_open`/`pnl_total`: a modeled leg is
/// entered at today's mark, so its P&L is zero today by construction, and
/// adding a float that is zero to within 1e-12 would only print the noise.
/// `count` stays the number of trades; the model is not one.
pub fn portfolio_for(
    state: &AppState,
    request: &dto::PortfolioRequest,
) -> ApiResult<dto::PortfolioStats> {
    let (book, priced) = state.view();
    let priced = priced?;
    let today = book.book.valuation_date;
    let (model, _) = model_position(
        &priced,
        today,
        &book.underlying,
        &request.model_legs,
        &request.model_units,
    )?;
    let has_model = model.is_some();
    let positions = positions_with_model(&book, &request.ids, model, EmptySelection::Nothing)?;
    let count = positions.len() - usize::from(has_model);
    let mut stats = dto::portfolio_stats(
        &book,
        &request.ids,
        &positions,
        &priced,
        &state.params,
        today,
    );
    stats.count = count;
    Ok(stats)
}

// -------------------------------------------------------------- risk graph

pub fn risk_graph(
    state: &AppState,
    request: dto::RiskGraphRequest,
) -> ApiResult<dto::RiskGraphResponse> {
    let (book, priced) = state.view();
    let priced = priced?;
    let today = book.book.valuation_date;
    let (model, model_warnings) = model_position(
        &priced,
        today,
        &book.underlying,
        &request.model_legs,
        &request.model_units,
    )?;
    let positions = book.with_settlements(
        positions_with_model(&book, &request.trade_ids, model, EmptySelection::WholeBook)?,
        &priced.marks(today),
    );
    let points = match request.points {
        Some(asked) => check_points(asked)?,
        // The operator's own number: clamped rather than refused, so a large
        // `[risk_graph] points` degrades to a drawable graph instead of
        // failing every request.
        None => state.config.risk_graph.points.min(MAX_POINTS),
    };
    if let Some(dates) = &request.dates {
        check_dates(dates, today)?;
    }
    let spec = RiskGraphSpec {
        price_range: request.price_range,
        points,
        dates: request.dates,
        vol_shift: request.vol_shift,
        vol_shift_by_expiry: request.vol_shift_by_expiry,
        spot_override: request.spot_override,
        include_realized: request.include_realized,
    };
    let graph = risk_graph::compute(&positions, &priced.valuation(), &spec)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let mut response = dto::RiskGraphResponse::of(graph);
    // The engine already warns about every leg not priced off its own vol
    // (`vol_fallback`); the model adds the `missing_quote` that says *why*
    // for a modeled contract the snapshot has no quote for. Deduplicated,
    // because a contract with no neighbour either is warned about by both.
    for warning in &model_warnings {
        let view = dto::pricing_warning(warning);
        if !response.warnings.contains(&view) {
            response.warnings.push(view);
        }
    }
    Ok(response)
}

pub fn what_if(state: &AppState, request: dto::WhatIfRequest) -> ApiResult<dto::WhatIfResponse> {
    // Destructured rather than borrowed field by field so the owned body the
    // handler parsed is consumed here, the way `risk_graph` consumes its own.
    let dto::WhatIfRequest {
        trade_ids,
        price,
        date,
        vol_shift,
        include_realized,
        model_legs,
        model_units,
        vol_shift_by_expiry,
    } = request;
    let (book, priced) = state.view();
    let priced = priced?;
    let today = book.book.valuation_date;
    let (model, _) = model_position(&priced, today, &book.underlying, &model_legs, &model_units)?;
    let positions = book.with_settlements(
        positions_with_model(&book, &trade_ids, model, EmptySelection::WholeBook)?,
        &priced.marks(today),
    );
    if !price.is_finite() || price <= 0.0 {
        return Err(ApiError::bad_request(format!(
            "price {price} is not a positive {} {}",
            book.underlying,
            if is_index(&book.underlying) {
                "level"
            } else {
                "price"
            }
        )));
    }
    let valuation = priced.valuation();
    let at = instant_for(&valuation, &positions, date, today)?;
    let outcome = risk_graph::what_if_with_shifts(
        &positions,
        &valuation,
        price,
        at,
        vol_shift,
        &vol_shift_by_expiry,
        include_realized,
    );
    Ok(dto::WhatIfResponse {
        pnl: outcome.pnl,
        greeks: outcome.greeks,
    })
}

/// A request the server refuses to size up, as problem+json the SPA can show.
fn out_of_range(detail: String) -> ApiError {
    ApiError::new(ErrorKind::Unprocessable, "out-of-range", detail).titled("Out of range")
}

pub fn check_points(points: usize) -> ApiResult<usize> {
    if points > MAX_POINTS {
        return Err(out_of_range(format!(
            "{points} price points is more than the {MAX_POINTS} a graph draws"
        )));
    }
    Ok(points)
}

/// Every date has to survive `now + n days` before the engine reaches it:
/// chrono's `DateTime + TimeDelta` panics on overflow rather than saturating,
/// and a request is data, not a reason to take the process down.
///
/// An `expiry:<date>` before today is **not** refused, however far back: a
/// persisted custom date list outlives its expiries, and the engine drops a
/// stale expiry with a `stale_graph_date` warning instead (as it does one
/// whose close passed earlier today), so the graph still renders.
pub fn check_dates(dates: &[GraphDate], today: NaiveDate) -> ApiResult<()> {
    if dates.len() > MAX_DATES {
        return Err(out_of_range(format!(
            "{} dates is more than the {MAX_DATES} a graph draws",
            dates.len()
        )));
    }
    for date in dates {
        let days = match date {
            GraphDate::Today => 0,
            GraphDate::Offset(days) => *days,
            GraphDate::Expiry(expiry) if *expiry < today => continue,
            GraphDate::Expiry(expiry) => (*expiry - today).num_days(),
        };
        check_offset(days, &date.to_string())?;
    }
    Ok(())
}

fn check_offset(days: i64, date: &str) -> ApiResult<()> {
    if days.saturating_abs() > MAX_DAY_OFFSET {
        return Err(out_of_range(format!(
            "{date} is {days} days from today; the engine prices at most \
             {MAX_DAY_OFFSET} days out"
        )));
    }
    Ok(())
}

/// What an empty id list means to a command when there is no model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EmptySelection {
    /// `risk_graph` and `what_if`: the whole open book — the Positions tab's
    /// graph with nothing ticked is the book's graph.
    WholeBook,
    /// `portfolio`: the empty set — the header's "Selected" stats with
    /// nothing selected are zero.
    Nothing,
}

/// The positions a `risk_graph`, `what_if` or `portfolio` request prices:
/// the selected trades, then the model's synthetic position when there is
/// one.
///
/// One rule for all three, because an empty id list is the only way the
/// contract can say "no trades": with a model, empty `ids` is **the model
/// alone**. The Model tab's trader who has ticked nothing is asking what the
/// legs they are building do on their own; drawing the whole book under them
/// would hide the shape they came to see (and the graph, the what-if
/// readout and the header would disagree about what "nothing" is). Without
/// a model, empty keeps each command's own meaning ([`EmptySelection`]), so
/// nothing changes for a caller that sends no model legs.
fn positions_with_model(
    book: &BookState,
    ids: &[String],
    model: Option<Position>,
    empty: EmptySelection,
) -> ApiResult<Vec<Position>> {
    let mut positions = match (ids.is_empty(), &model, empty) {
        (true, Some(_), _) | (true, None, EmptySelection::Nothing) => Vec::new(),
        (true, None, EmptySelection::WholeBook) => book.open_positions(),
        (false, _, _) => book.select(ids)?,
    };
    positions.extend(model);
    Ok(positions)
}

/// Turn a calendar date into the instant the engine prices at —
/// [`wingspan_pricing::time::what_if_instant`], the rule the graph's lines
/// are drawn by: today is `now` (the T+0 line); the expiry of any priced leg
/// is that date's PM close, the instant its `expiry:<date>` line is drawn at;
/// any other date is `now` shifted by whole calendar days, the instant a
/// `T+n` line is drawn at. So a what-if on a drawn line's date lands exactly
/// on that line.
///
/// A date before the valuation date is refused (422 `out-of-range`): a
/// what-if has no meaning before `now`. So is one the shift cannot represent,
/// here rather than in chrono's arithmetic.
fn instant_for(
    valuation: &Valuation<'_>,
    positions: &[Position],
    date: NaiveDate,
    valuation_date: NaiveDate,
) -> ApiResult<DateTime<Utc>> {
    if date < valuation_date {
        return Err(out_of_range(format!(
            "{date} is before the valuation date {valuation_date}; a what-if cannot look back"
        )));
    }
    let today = wingspan_core::calendar::market_date(valuation.now);
    check_offset((date - today).num_days(), &date.to_string())?;
    Ok(wingspan_pricing::time::what_if_instant(
        valuation.now,
        wingspan_pricing::position::legs(positions),
        date,
    ))
}

// ------------------------------------------------------------------- model

/// The id of the synthetic position the Model tab's legs become. A book
/// trade's id is a slug *plus its open date* (`m1-2026-07-14`), so this can
/// never collide with one.
pub const MODEL_POSITION_ID: &str = "model";
/// The most modeled legs a request may carry, and the most contracts
/// `set_model_contracts` registers: a ticket a human builds by hand, and a
/// bound on the quote universe a hostile page could grow.
pub const MAX_MODEL_LEGS: usize = 64;
/// The largest |qty| one modeled leg may carry.
pub const MAX_MODEL_QTY: i32 = 999;
/// The largest |qty| of units (shares) one modeled entry may carry. A request
/// holds at most [`MAX_MODEL_LEGS`] entries of them.
pub const MAX_MODEL_UNITS: i32 = 100_000;
/// The highest strike a modeled contract may name — far past any listed SPX
/// strike, and nowhere near the end of an OSI symbol's eight digits.
const MAX_MODEL_STRIKE: Decimal = Decimal::from_parts(100_000, 0, 0, false, 0);
/// An OSI symbol carries a strike to three decimals; a finer one has no
/// symbol at all.
const STRIKE_DECIMALS: u32 = 3;
/// An OSI root is at most six characters.
const MAX_ROOT_LEN: usize = 6;

/// A [`dto::ModelContractDto`] as the contract the engine prices — or the
/// problem the SPA shows instead.
///
/// A malformed contract (another underlying, a root that is not a root, a
/// settlement the root's own rule contradicts) is a `bad-request`; one that is
/// well-formed but outside what the engine will price (a strike ≤ 0 or past
/// [`MAX_MODEL_STRIKE`], an expiry before `today` or past
/// [`MAX_DAY_OFFSET`]) is `out-of-range`, the slug the risk graph already
/// answers for a request it will not size up.
pub fn model_contract(
    contract: &dto::ModelContractDto,
    underlying: &str,
    today: NaiveDate,
) -> ApiResult<OptionContract> {
    contract_of(contract, underlying, today, Expired::Refuse)
}

/// Whether a contract that expired before the valuation date is acceptable.
/// Only `commit_model` allows one, and then only to close it: every command
/// that *prices* a model leg refuses it, because an expired leg has no
/// surface to price it on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expired {
    Refuse,
    Allow,
}

/// [`model_contract`], with the expired-leg rule chosen by the caller.
fn contract_of(
    contract: &dto::ModelContractDto,
    underlying: &str,
    today: NaiveDate,
    expired: Expired,
) -> ApiResult<OptionContract> {
    let named = modeled_underlying(
        contract.underlying.as_deref(),
        underlying,
        "modeled contract",
    )?;
    let root = contract.root.as_str();
    if root.is_empty()
        || root.len() > MAX_ROOT_LEN
        || !root
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return Err(ApiError::bad_request(format!(
            "`{root}` is not an option root (one to {MAX_ROOT_LEN} capital letters or digits)"
        )));
    }
    // A root belongs to one underlying: `SPXW` on an XSP contract (or `XSP`
    // on an SPX one) would price one product and order another. Every root
    // Wingspan can price is known, so one that is not (`AAPL1`, `VIX`) is a
    // contract it cannot.
    match underlying_of_root(root) {
        Some(owner) if owner == named => {}
        Some(owner) => {
            return Err(ApiError::bad_request(format!(
                "{root} is an {owner} root, not an {named} one"
            )));
        }
        None => {
            return Err(ApiError::bad_request(format!(
                "{root} is not an {named} root"
            )));
        }
    }
    let settlement = match contract.settlement {
        dto::SettlementDto::Am => Settlement::Am,
        dto::SettlementDto::Pm => Settlement::Pm,
    };
    // Settlement comes from the root, never from the calendar — and a
    // request that contradicts the root's own rule would price an SPX
    // contract at the wrong instant, so it is refused rather than believed.
    if let Some(rule) = settlement_for_root(named, root) {
        if rule != settlement {
            return Err(ApiError::bad_request(format!(
                "{root} options settle {}, not {}",
                dto::settlement_name(rule),
                dto::settlement_name(settlement)
            )));
        }
    }
    let multiplier = contract.multiplier.unwrap_or(DEFAULT_MULTIPLIER);
    if multiplier == 0 {
        return Err(ApiError::bad_request(
            "a modeled contract's multiplier must be positive",
        ));
    }

    let strike = Decimal::from_f64(contract.strike)
        .map(|d| d.normalize())
        .filter(|d| *d > Decimal::ZERO && *d <= MAX_MODEL_STRIKE)
        .ok_or_else(|| {
            out_of_range(format!(
                "strike {} is outside (0, {MAX_MODEL_STRIKE}]",
                contract.strike
            ))
        })?;
    if strike.scale() > STRIKE_DECIMALS {
        return Err(ApiError::bad_request(format!(
            "strike {strike} has more than the {STRIKE_DECIMALS} decimals an option symbol carries"
        )));
    }

    if contract.expiry < today && expired == Expired::Refuse {
        return Err(out_of_range(format!(
            "{} expired before {today}; a modeled leg must be live",
            contract.expiry
        )));
    }
    check_offset(
        (contract.expiry - today).num_days(),
        &contract.expiry.to_string(),
    )?;

    Ok(OptionContract {
        underlying: named.to_string(),
        root: root.to_string(),
        expiry: contract.expiry,
        settlement,
        strike,
        right: match contract.right {
            dto::RightDto::Call => Right::Call,
            dto::RightDto::Put => Right::Put,
        },
        multiplier,
    })
}

/// The underlying a modeled (or charted) contract names, checked against the
/// active one: absent ⇒ `active`; otherwise it must be a product of `active`
/// ([`products_of`]: SPX or XSP while SPX is active). Anything else is the
/// [`wrong_underlying`] refusal (`what`: `modeled contract`, `chain`).
pub fn modeled_underlying<'a>(
    named: Option<&'a str>,
    active: &'a str,
    what: &str,
) -> ApiResult<&'a str> {
    let named = named.unwrap_or(active);
    if products_of(active).iter().any(|product| product == named) {
        return Ok(named);
    }
    Err(wrong_underlying(what, active, named))
}

/// `a chain must be on SPX or XSP, not FOO` — a `bad-request`.
#[must_use]
pub fn wrong_underlying(what: &str, active: &str, named: &str) -> ApiError {
    ApiError::bad_request(format!(
        "a {what} must be on {}, not {named}",
        products_of(active).join(" or ")
    ))
}

/// The multiplier a modeled contract takes when it names none: every listed
/// option's.
const DEFAULT_MULTIPLIER: u32 = 100;

/// The Model tab's legs as one synthetic [`Position`] with the id
/// [`MODEL_POSITION_ID`] — the helper `risk_graph`, `what_if` and
/// `portfolio` share, so the three can never price a model differently.
///
/// Every leg is entered **at the current mark**: `avg_cost` is the model's
/// value of the contract right now — the solved surface's own mark when the
/// contract is quoted (the solve reproduces it exactly), else the model value
/// at a neighbouring strike's vol — and `net_cash_flow` is what buying (or
/// selling) the lot at that price would cost, with no fees. So a modeled leg
/// is worth nothing today at spot: the `t0` line still meets `pnl_total` at
/// spot, and what the model changes is the *shape* — away from spot, at a
/// later date, under a vol shift.
///
/// Legs on the same contract are summed and a zero total dropped, so
/// `Ok((None, _))` means "no model" whether the list was empty or cancelled
/// itself out. Units of the underlying follow the same rules, entered at
/// [`Valuation::unit_value_now`]; the position holds both, and there is none
/// only when neither is left. The warnings are one `missing_quote` per modeled contract the
/// snapshot does not quote — `set_model_contracts` is what clears them.
pub fn model_position(
    priced: &PricedMarket,
    today: NaiveDate,
    underlying: &str,
    legs: &[dto::ModelLegDto],
    units: &[dto::ModelUnitDto],
) -> ApiResult<(Option<Position>, Vec<PricingWarning>)> {
    let netted = netted_model_legs(legs, underlying, today, Expired::Refuse)?;
    let netted_units = netted_model_units(units, underlying)?;
    if netted.is_empty() && netted_units.is_empty() {
        return Ok((None, Vec::new()));
    }

    let valuation = priced.valuation();
    let mut position = Position::new(MODEL_POSITION_ID, Vec::with_capacity(netted.len()));
    let mut warnings = Vec::new();
    for (contract, qty) in netted {
        let code = contract.to_tos_code();
        let mark = valuation.value_now(&contract);
        let Some(avg_cost) = Decimal::from_f64(mark).filter(|_| mark.is_finite()) else {
            return Err(ApiError::bad_request(format!(
                "{code} has no finite model value to enter it at"
            )));
        };
        if !is_quoted(priced, &contract) {
            warnings.push(PricingWarning::MissingQuote { contract: code });
        }
        let leg = PositionLeg::with_cost(contract, qty, avg_cost);
        position.net_cash_flow -= avg_cost * Decimal::from(qty) * Decimal::from(leg.multiplier);
        position.legs.push(leg);
    }
    for (symbol, qty) in netted_units {
        let level = valuation.unit_value_now(&symbol);
        let Some(avg_cost) = Decimal::from_f64(level).filter(|_| level.is_finite()) else {
            return Err(ApiError::bad_request(format!(
                "{symbol} has no finite level to enter it at"
            )));
        };
        position.net_cash_flow -= avg_cost * Decimal::from(qty);
        position.units.push(UnitLeg {
            underlying: symbol,
            qty,
            avg_cost: Some(avg_cost),
        });
    }
    Ok((Some(position), warnings))
}

/// The Model tab's legs, validated and netted: every limit checked, every
/// contract through [`model_contract`], legs on the same contract summed and
/// a zero total dropped. An empty map means "no model" — whether the list was
/// empty or cancelled itself out. The one gate [`model_position`] and
/// [`model_orders`] share, so the ticket's orders can never be refused (or
/// accepted) differently from the graph that draws them.
fn netted_model_legs(
    legs: &[dto::ModelLegDto],
    underlying: &str,
    today: NaiveDate,
    expired: Expired,
) -> ApiResult<BTreeMap<OptionContract, i32>> {
    if legs.len() > MAX_MODEL_LEGS {
        return Err(out_of_range(format!(
            "{} modeled legs is more than the {MAX_MODEL_LEGS} a model holds",
            legs.len()
        )));
    }
    let mut netted: BTreeMap<OptionContract, i32> = BTreeMap::new();
    for leg in legs {
        if leg.qty == 0 || leg.qty.saturating_abs() > MAX_MODEL_QTY {
            return Err(out_of_range(format!(
                "a modeled quantity of {} is not a whole number of contracts between \
                 1 and {MAX_MODEL_QTY} either way",
                leg.qty
            )));
        }
        let contract = contract_of(&leg.contract, underlying, today, expired)?;
        // At most 64 × 999 either way, so the sum cannot overflow an i32.
        *netted.entry(contract).or_default() += leg.qty;
    }
    netted.retain(|_, qty| *qty != 0);
    Ok(netted)
}

/// [`netted_model_legs`] for units of the underlying: every limit checked,
/// the same product summed, a zero total dropped.
fn netted_model_units(
    units: &[dto::ModelUnitDto],
    underlying: &str,
) -> ApiResult<BTreeMap<String, i32>> {
    if units.len() > MAX_MODEL_LEGS {
        return Err(out_of_range(format!(
            "{} modeled units is more than the {MAX_MODEL_LEGS} a model holds",
            units.len()
        )));
    }
    let mut netted: BTreeMap<String, i32> = BTreeMap::new();
    for unit in units {
        let product = modeled_underlying(Some(&unit.underlying), underlying, "modeled unit")?;
        if unit.qty == 0 || unit.qty.saturating_abs() > MAX_MODEL_UNITS {
            return Err(out_of_range(format!(
                "a modeled quantity of {} is not a whole number of {} between 1 and \
                 {MAX_MODEL_UNITS} either way",
                unit.qty,
                unit_noun(product, 2)
            )));
        }
        // At most 64 × 100,000 either way, so the sum cannot overflow an i32.
        *netted.entry(product.to_string()).or_default() += unit.qty;
    }
    netted.retain(|_, qty| *qty != 0);
    Ok(netted)
}

/// What one unit of `underlying` is worth now, to the cent (halves away from
/// zero): the limit on its order line and the price a commit books it at.
fn unit_price(valuation: &Valuation<'_>, underlying: &str) -> Option<Decimal> {
    let level = valuation.unit_value_now(underlying);
    Decimal::from_f64(level)
        .filter(|_| level.is_finite())
        .map(|d| d.round_dp_with_strategy(2, rust_decimal::RoundingStrategy::MidpointAwayFromZero))
}

/// Whether the snapshot prices `contract` off its own quote. The same rule
/// `AppState::set_model_contracts` reports `missing` by: a quote with no mark
/// solves no IV, so the leg is priced off a neighbour's vol exactly as if it
/// had not been quoted at all — and the graph must say so at `warn`, not only
/// as an info-level `vol_fallback`.
fn is_quoted(priced: &PricedMarket, contract: &OptionContract) -> bool {
    priced
        .quote_for(contract)
        .is_some_and(|quote| quote.mark.is_some())
}

/// The Model tab's legs as thinkorswim order lines — `model_orders`.
///
/// The legs are refused by exactly the rules the graph's are
/// ([`netted_model_legs`]), then [`tos_format::group`] splits the netted bag
/// into the spreads TOS names (an iron condor stays one `IRON CONDOR`, an
/// unbalanced fly becomes a `BUTTERFLY` plus a `VERTICAL`, …) and
/// [`tos_format::render`] writes each one. Every leg is valued with
/// `value_now` — the price [`model_position`] enters the same leg at — so the
/// limit on a line is the net mark the graph is drawn from, not a second
/// opinion of it. A leg with no finite value leaves its order's price out
/// (`net_price: None`, no `@… LMT`) rather than writing a made-up one.
///
/// Modeled shares are a line of their own each, after the options'; index
/// units cannot be traded, so each is a sentence in `notes` instead.
///
/// No model at all is `{ orders: [], text: "" }` and needs no market; any
/// leg or unit needs one, with the same 503 as `portfolio` when there is none
/// yet.
pub fn model_orders(
    state: &AppState,
    request: &dto::ModelOrdersRequest,
) -> ApiResult<dto::ModelOrdersResponse> {
    let (book, priced) = state.view();
    let netted = netted_model_legs(
        &request.model_legs,
        &book.underlying,
        book.book.valuation_date,
        Expired::Refuse,
    )?;
    let units = netted_model_units(&request.model_units, &book.underlying)?;
    if netted.is_empty() && units.is_empty() {
        return Ok(dto::ModelOrdersResponse {
            orders: Vec::new(),
            stock_orders: Vec::new(),
            notes: Vec::new(),
            text: String::new(),
        });
    }
    let priced = priced?;
    let valuation = priced.valuation();
    // Valued once per contract: the orders only ever regroup these.
    let values: BTreeMap<&OptionContract, Option<Decimal>> = netted
        .keys()
        .map(|contract| {
            let value = valuation.value_now(contract);
            (
                contract,
                Decimal::from_f64(value).filter(|_| value.is_finite()),
            )
        })
        .collect();

    let legs: Vec<(OptionContract, i32)> = netted.iter().map(|(c, q)| (c.clone(), *q)).collect();
    let mut text = String::new();
    let orders = tos_format::group(&legs)
        .into_iter()
        .map(|order| {
            let price =
                tos_format::limit_price(&order, |contract| values.get(contract).copied().flatten());
            let line = tos_format::render(&order, price);
            text.push_str(&line);
            text.push('\n');
            dto::TosOrderDto {
                strategy: order.strategy,
                side: order.side,
                qty: order.qty,
                line,
                net_price: price.map(dto::money),
                unquoted: order
                    .legs
                    .iter()
                    .filter(|(contract, _)| !is_quoted(&priced, contract))
                    .map(|(contract, _)| contract.to_tos_code())
                    .collect(),
                legs: order
                    .legs
                    .iter()
                    .map(|(contract, qty)| dto::TosOrderLegDto {
                        contract: dto::ContractDto::of(contract),
                        qty: *qty,
                    })
                    .collect(),
            }
        })
        .collect();
    let mut stock_orders = Vec::new();
    let mut notes = Vec::new();
    for (symbol, qty) in units {
        if is_index(&symbol) {
            notes.push(format!(
                "{symbol} units are not tradable: no order line for {qty:+} {symbol}."
            ));
            continue;
        }
        let price = unit_price(&valuation, &symbol);
        let order = StockOrder {
            side: if qty > 0 { Side::Buy } else { Side::Sell },
            qty: qty.unsigned_abs(),
            symbol,
        };
        let line = tos_format::render_stock(&order, price);
        text.push_str(&line);
        text.push('\n');
        stock_orders.push(dto::StockOrderDto {
            side: order.side,
            qty: order.qty,
            symbol: order.symbol,
            price: price.map(dto::money),
            line,
        });
    }
    Ok(dto::ModelOrdersResponse {
        orders,
        stock_orders,
        notes,
        text,
    })
}

/// Register the Model tab's contracts with the quote universe and refresh
/// once — see [`AppState::set_model_contracts`]. Validated in full before
/// anything is registered, so a refused request leaves the previous extras
/// exactly as they were.
pub async fn set_model_contracts(
    state: &AppState,
    request: dto::SetModelContractsRequest,
) -> ApiResult<dto::SetModelContractsResponse> {
    if request.contracts.len() > MAX_MODEL_LEGS {
        return Err(out_of_range(format!(
            "{} modeled contracts is more than the {MAX_MODEL_LEGS} a model holds",
            request.contracts.len()
        )));
    }
    let today = state.valuation_date();
    let active = state.underlying();
    let contracts = request
        .contracts
        .iter()
        .map(|c| model_contract(c, &active, today))
        .collect::<ApiResult<Vec<_>>>()?;
    let outcome = state.set_model_contracts(contracts).await?;
    Ok(dto::SetModelContractsResponse {
        contracts: outcome.contracts,
        quoted: outcome.quoted,
        missing: outcome.missing,
        refreshed: outcome.refreshed,
        detail: outcome.detail,
    })
}

// ------------------------------------------------------------------- chain

/// The listed expirations of the active underlying, or of a product of it
/// (XSP) — `chain_expirations`. See [`AppState::chain_expirations`].
///
/// `dte` is measured from the market date (the injected clock's date in New
/// York), the same day the listing drops expired entries against, so it is
/// never negative.
pub async fn chain_expirations(
    state: &AppState,
    request: dto::ChainExpirationsRequest,
) -> ApiResult<dto::ChainExpirationsResponse> {
    let active = state.settled_book().underlying.clone();
    let product = modeled_underlying(request.underlying.as_deref(), &active, "chain")?;
    let listing = state.chain_expirations(product).await?;
    let today = state.market.market_date();
    Ok(dto::ChainExpirationsResponse {
        as_of: listing.as_of,
        source: listing.source,
        underlying: product.to_string(),
        stale: listing.stale,
        degraded: listing.degraded,
        expirations: listing
            .expirations
            .iter()
            .map(|e| dto::ChainExpiryDto::of(e, today))
            .collect(),
    })
}

/// Every strike of one listed `(expiry, root)` — `option_chain`. See
/// [`AppState::option_chain`] for the order the errors are checked in.
///
/// `underlying` (absent ⇒ the active one) is checked like a modeled
/// contract's before anything is fetched. An XSP chain is on root `XSP`; the
/// index's PM root (`SPXW`) is accepted as an alias of it, and its AM root is
/// refused (XSP has no AM options).
pub async fn option_chain(
    state: &AppState,
    request: dto::OptionChainRequest,
) -> ApiResult<dto::OptionChainResponse> {
    let active = state.settled_book().underlying.clone();
    let product = modeled_underlying(request.underlying.as_deref(), &active, "chain")?;
    let own_root = weekly_root(product);
    let mut root = request.root.as_str();
    if let Some((base, _)) = index_proxy(product) {
        let pm_root = weekly_root(base);
        if settlement_for_root(base, root) == Some(Settlement::Am) {
            return Err(ApiError::bad_request(format!(
                "{product} options settle pm, and {root} {} is an AM-settled {base} expiration; \
                 ask for {pm_root}",
                request.expiry
            )));
        }
        if root == pm_root {
            root = &own_root;
        }
    }
    let mut chain = state
        .option_chain(product, request.expiry, root, request.scope)
        .await?;
    if chain.priced_from.is_some() {
        // XSP lists whole-dollar strikes for most expirations, so a
        // fractional strike off SPX's grid survives only when the book holds
        // that very contract or the model registered it. Never matched
        // through the proxy: the market's extra universe holds proxies too,
        // and a modeled SPXW P7725 must not pin an XSP P772.5.
        let book = state.book();
        let modeled = state.model_contracts();
        chain = chain.whole_strikes_only(|c| book.contracts.contains(c) || modeled.contains(c));
    }
    Ok(dto::OptionChainResponse {
        as_of: chain.quotes.as_of,
        source: chain.quotes.source.clone(),
        stale: chain.quotes.stale,
        degraded: chain.quotes.degraded.clone(),
        underlying: product.to_string(),
        spot: chain.spot,
        expiry: chain.expiry.expiry,
        root: chain.expiry.root.clone(),
        settlement: dto::settlement_name(chain.expiry.settlement),
        dte: chain.dte,
        forward: chain.forward,
        rows: dto::chain_rows(&chain.quotes.quotes, &chain.analytics),
        warnings: chain.warning_views(),
        greeks_source: dto::chain_greeks_source(&chain.analytics),
        priced_from: chain.priced_from,
    })
}

// -------------------------------------------------------- underlying stats

/// The calendar days [`dto::UnderlyingStats::iv`] is quoted at.
const STATS_IV_DAYS: u32 = 30;
/// Expirations nearer than this are left out of it: their vol is mostly the
/// next few sessions' news.
const STATS_IV_MIN_DAYS: i64 = 7;

/// `underlying_stats`: a product's day range and 30-day at-the-money vol.
///
/// 400 `bad-request` for a product that is not the active group's, 503
/// `no-market-data` with no snapshot. Anything else that fails leaves its own
/// fields `null`: the two are fetched side by side and neither waits on, or
/// fails for, the other.
pub async fn underlying_stats(
    state: &AppState,
    request: dto::UnderlyingStatsRequest,
) -> ApiResult<dto::UnderlyingStats> {
    let (book, priced) = state.view();
    let product = modeled_underlying(request.underlying.as_deref(), &book.underlying, "quote")?;
    let priced = priced?;
    let (range, vol) = futures::join!(
        state.market.day_range(product),
        thirty_day_iv(state, &priced, product)
    );
    // All four or none: half a range beside dashes explains nothing.
    let range = range.and_then(|r| Some((r.open?, r.high?, r.low?, r.session)));
    let (iv, iv_expiries, iv_source) = match vol {
        Some((iv, expiries, source)) => (Some(iv), expiries, Some(source)),
        None => (None, Vec::new(), None),
    };
    Ok(dto::UnderlyingStats {
        underlying: product.to_string(),
        as_of: priced.snapshot.as_of,
        open: range.map(|r| dto::money(r.0)),
        high: range.map(|r| dto::money(r.1)),
        low: range.map(|r| dto::money(r.2)),
        session: range.map(|r| r.3),
        iv,
        iv_days: STATS_IV_DAYS,
        iv_expiries,
        iv_source,
    })
}

/// `product`'s at-the-money vol at [`STATS_IV_DAYS`], the expirations behind
/// it and the provider that quoted them. `None` for every reason there is
/// none, with a `debug!` line saying which.
async fn thirty_day_iv(
    state: &AppState,
    priced: &PricedMarket,
    product: &str,
) -> Option<(f64, Vec<NaiveDate>, String)> {
    let instant = state.travelling_at();
    let listing = state
        .market
        .expirations_of(product)
        .await
        .inspect_err(|err| tracing::debug!(product, "underlying_stats: no expirations: {err}"))
        .ok()?;
    let expiries = iv_expiries(&listing.expirations, state.market.market_date());
    let quotes = state
        .market
        .atm_quotes(product, &expiries)
        .await
        .inspect_err(|err| tracing::debug!(product, "underlying_stats: no quotes: {err}"))
        .ok()?;
    if state.travelling_at() != instant {
        // The quotes may be of another instant than the level is.
        return None;
    }
    let vol = constant_maturity_iv(
        quotes.as_of,
        product,
        priced.valuation().unit_value_now(product),
        &quotes.quotes,
        &state.params,
        STATS_IV_DAYS,
    )?;
    Some((vol.iv, vol.expiries, quotes.source))
}

/// The listed expirations either side of [`STATS_IV_DAYS`] from `today`: one
/// that is exactly there alone, else the last before and the first after,
/// whichever exist. One entry a date, PM over AM.
fn iv_expiries(listed: &[ChainExpiry], today: NaiveDate) -> Vec<ChainExpiry> {
    let mut by_dte: BTreeMap<i64, &ChainExpiry> = BTreeMap::new();
    for expiry in listed {
        let dte = expiry.dte(today);
        if dte < STATS_IV_MIN_DAYS {
            continue;
        }
        let entry = by_dte.entry(dte).or_insert(expiry);
        if entry.settlement == Settlement::Am && expiry.settlement == Settlement::Pm {
            *entry = expiry;
        }
    }
    let target = i64::from(STATS_IV_DAYS);
    if let Some(exact) = by_dte.get(&target) {
        return vec![(*exact).clone()];
    }
    let before = by_dte.range(..target).next_back();
    let after = by_dte.range(target..).next();
    before
        .into_iter()
        .chain(after)
        .map(|(_, expiry)| (*expiry).clone())
        .collect()
}

// ----------------------------------------------------------- trade source

/// The one body every `/trades/source` verb answers with.
///
/// One [`AppState::published`] load, so the source and the counts below it
/// are always the same publish's — a reload landing in between here would
/// otherwise pair one source's `label` with another's leg counts.
#[must_use]
pub fn trade_source(state: &AppState) -> dto::TradeSourceDto {
    let published = state.published();
    let source = &published.source;
    let book = &published.book.book;
    dto::TradeSourceDto {
        kind: source.kind,
        label: source.label(),
        tab: source.tab(),
        path: source.path(),
        open_trades: book.open_trades().count(),
        closed_trades: book.closed_trades().count(),
        legs: source.legs,
        rows_skipped: source.rows_skipped,
        chosen_at: source.chosen_at,
        fetched_at: source.fetched_at,
        stale: source.stale,
        detail: source.detail.clone(),
        auto_refresh_secs: state.config.trades.poll_interval().map(|d| d.as_secs()),
        recent: state
            .recent_sources()
            .iter()
            .map(dto::RecentSourceDto::of)
            .collect(),
        account: crate::accounts::active_entry(state).map(|entry| dto::TradeSourceAccountDto {
            writable: entry.model.is_some(),
            id: entry.id,
            name: entry.name,
            kind: entry.kind,
        }),
    }
}

// --------------------------------------------------------------- accounts

/// Every account the status-bar menu offers (`docs/IPC.md` §accounts).
/// Never fails: a registry that cannot be read simply lists no model
/// accounts.
#[must_use]
pub fn accounts(state: &AppState) -> dto::AccountsResponse {
    let entries = crate::accounts::entries(state);
    dto::AccountsResponse {
        active_id: entries.iter().find(|e| e.active).map(|e| e.id.clone()),
        accounts: entries.iter().map(dto::AccountDto::of).collect(),
        default_fees: dto::AccountFeesDto::of(crate::accounts::Fees::default()),
    }
}

/// Switch to an account by id — `set_trade_source` with the request Rust
/// already holds for it. Answers like it.
pub async fn select_account(
    state: &Arc<AppState>,
    request: dto::SelectAccountRequest,
) -> ApiResult<dto::TradeSourceDto> {
    tracing::info!(account = %request.id, "select_account: switching");
    state.select_account(&request.id).await?;
    Ok(trade_source(state))
}

fn fees_from(
    base: crate::accounts::Fees,
    standard: Option<f64>,
    xsp: Option<f64>,
    other: Option<f64>,
    share: Option<f64>,
) -> ApiResult<crate::accounts::Fees> {
    Ok(crate::accounts::Fees {
        fee_per_contract: standard
            .map(|f| crate::accounts::fee_from_f64(f, "fee_per_contract"))
            .transpose()?
            .unwrap_or(base.fee_per_contract),
        fee_per_contract_xsp: xsp
            .map(|f| crate::accounts::fee_from_f64(f, "fee_per_contract_xsp"))
            .transpose()?
            .unwrap_or(base.fee_per_contract_xsp),
        fee_per_contract_other: other
            .map(|f| crate::accounts::fee_from_f64(f, "fee_per_contract_other"))
            .transpose()?
            .unwrap_or(base.fee_per_contract_other),
        fee_per_share: share
            .map(crate::accounts::share_fee_from_f64)
            .transpose()?
            .unwrap_or(base.fee_per_share),
    })
}

/// Create a model account (and, by default, switch to it).
pub async fn create_account(
    state: &Arc<AppState>,
    request: dto::CreateAccountRequest,
) -> ApiResult<dto::CreateAccountResponse> {
    let fees = fees_from(
        crate::accounts::Fees::default(),
        request.fee_per_contract,
        request.fee_per_contract_xsp,
        request.fee_per_contract_other,
        request.fee_per_share,
    )?;
    // A persisted fact about the present, never the travelled-to instant.
    let created =
        crate::accounts::create(&state.state_dir(), &request.name, fees, state.wall_now())?;
    let trade_source = if request.select {
        state.select_account(&created.id).await?;
        Some(trade_source(state))
    } else {
        None
    };
    let account = crate::accounts::entries(state)
        .iter()
        .find(|entry| entry.id == created.id)
        .map(dto::AccountDto::of)
        .ok_or_else(|| ApiError::internal("the new account is missing from the list"))?;
    Ok(dto::CreateAccountResponse {
        account,
        trade_source,
    })
}

/// Rename a model account or change its fees. Registry only: no reload and
/// no event.
///
/// Takes the request by value like every other command: the transports hand
/// over what they deserialised.
#[allow(clippy::needless_pass_by_value)]
pub fn update_account(
    state: &AppState,
    request: dto::UpdateAccountRequest,
) -> ApiResult<dto::AccountDto> {
    let entries = crate::accounts::entries(state);
    let Some(entry) = entries.iter().find(|entry| entry.id == request.id) else {
        return Err(ApiError::not_found(format!("no account `{}`", request.id)));
    };
    let Some(model) = entry.model.as_ref() else {
        return Err(crate::accounts::read_only(
            "only a model account has a name or fees of Wingspan's to edit",
        ));
    };
    let fees = fees_from(
        model.fees(),
        request.fee_per_contract,
        request.fee_per_contract_xsp,
        request.fee_per_contract_other,
        request.fee_per_share,
    )?;
    crate::accounts::update(
        &state.state_dir(),
        &request.id,
        request.name.as_deref(),
        Some(fees),
    )?;
    crate::accounts::entries(state)
        .iter()
        .find(|entry| entry.id == request.id)
        .map(dto::AccountDto::of)
        .ok_or_else(|| ApiError::internal("the account is missing from the list"))
}

/// Delete a model account: its registry entry, its CSV and its `.bak`
/// (`docs/IPC.md` §delete_account). Refuses exactly as [`update_account`]
/// does for the same id — 404 `not-found` for an id `accounts` does not list,
/// 422 `account-read-only` for a live sheet or an import (a configured CSV
/// included) — and, with the same slug, a model account whose file is the
/// `[trades] csv_path` (or the CLI's source) the app is configured to read:
/// deleting it would pull the configured book out from under the app.
///
/// When the account is the active one the app behaves exactly as after
/// Clear (`trades_changed` and all); otherwise the active source is left
/// alone. Never jumps to another account.
#[allow(clippy::needless_pass_by_value)]
pub async fn delete_account(
    state: &Arc<AppState>,
    request: dto::DeleteAccountRequest,
) -> ApiResult<dto::DeleteAccountResponse> {
    let entries = crate::accounts::entries(state);
    let Some(entry) = entries.iter().find(|entry| entry.id == request.id) else {
        return Err(ApiError::not_found(format!("no account `{}`", request.id)));
    };
    if entry.model.is_none() {
        return Err(crate::accounts::read_only(
            "only a model account can be deleted: a live sheet or an imported CSV is never \
             deleted by Wingspan",
        ));
    }
    let state_dir = state.state_dir();
    let file = crate::accounts::file_path(&state_dir, &request.id);
    let configured = state.config.trades.resolved_csv_path();
    let source = state.source();
    let read_by_config = configured
        .iter()
        .chain(
            source
                .path()
                .filter(|_| source.kind != crate::source::SourceKind::Csv)
                .iter(),
        )
        .any(|path| crate::accounts::same_account_file(&state_dir, path, &file));
    if read_by_config {
        return Err(crate::accounts::read_only(format!(
            "{}.csv is the trade file the configuration names ([trades] csv_path); point that \
             elsewhere before deleting the account",
            request.id
        )));
    }
    tracing::info!(account = %request.id, "delete_account: deleting");
    let deleted = state.delete_account(&request.id).await?;
    Ok(dto::DeleteAccountResponse {
        deleted: dto::DeletedAccountDto {
            id: deleted.id,
            name: deleted.name,
        },
        trade_source: trade_source(state),
    })
}

// ----------------------------------------------------------------- commit

fn invalid_commit(detail: impl Into<String>) -> ApiError {
    ApiError::new(ErrorKind::Unprocessable, "invalid-commit", detail)
}

/// The most trades one commit may name.
const MAX_COMMIT_TRADES: usize = 64;
/// The largest price a commit will write.
const MAX_COMMIT_PRICE: Decimal = Decimal::from_parts(100_000, 0, 0, false, 0);

/// A commit's price as the file can hold it: 0 to [`MAX_COMMIT_PRICE`], at
/// most 4 decimals.
fn commit_price(raw: f64) -> ApiResult<Decimal> {
    Decimal::from_f64(raw)
        .filter(|_| raw.is_finite())
        .map(|d| d.normalize())
        .filter(|d| *d >= Decimal::ZERO && *d <= MAX_COMMIT_PRICE && d.scale() <= 4)
        .ok_or_else(|| {
            out_of_range(format!(
                "a price of {raw} is not between 0 and {MAX_COMMIT_PRICE} with at most 4 decimals"
            ))
        })
}

/// Book the model legs and units into the active model account as if they had been
/// traded now — `commit_model`. See `docs/IPC.md` for the order the checks
/// run in, which this follows.
///
/// `dry_run` plans and answers without writing a byte; a real commit
/// replaces the account's file, reloads the book and emits `trades_changed`.
pub async fn commit_model(
    state: &AppState,
    request: dto::CommitModelRequest,
) -> ApiResult<dto::CommitModelResponse> {
    // 1. The account.
    let account = state.active_model_account().ok_or_else(|| {
        crate::accounts::read_only(
            "Commit is for model accounts: the active account is not one, so nothing can be \
             written to it",
        )
    })?;
    let today = state.today();
    let active = state.underlying();

    // 2. The legs: validated and netted exactly as the graph's are — except
    // that a contract that expired before today is accepted here, to be
    // closed at its settlement (the core planner refuses one that would
    // open).
    let model_legs: Vec<dto::ModelLegDto> = request
        .legs
        .iter()
        .map(|leg| dto::ModelLegDto {
            contract: leg.contract.clone(),
            qty: leg.qty,
        })
        .collect();
    let model_units: Vec<dto::ModelUnitDto> = request
        .units
        .iter()
        .map(|unit| dto::ModelUnitDto {
            underlying: unit.underlying.clone(),
            qty: unit.qty,
        })
        .collect();
    let netted_legs = netted_model_legs(&model_legs, &active, today, Expired::Allow)?;
    let netted_units = netted_model_units(&model_units, &active)?;
    // What the request asks a price for, in its own order.
    let mut asked: Vec<(Instrument, Option<f64>)> = Vec::new();
    for leg in &request.legs {
        let contract = contract_of(&leg.contract, &active, today, Expired::Allow)?;
        if !netted_legs.contains_key(&contract) {
            continue;
        }
        if contract.multiplier != 100 {
            return Err(invalid_commit(format!(
                "{} has multiplier {}; a Legs row cannot carry one other than 100",
                contract.to_tos_code(),
                contract.multiplier
            )));
        }
        asked.push((contract.into(), leg.price));
    }
    asked.extend(
        request
            .units
            .iter()
            .filter(|unit| netted_units.contains_key(&unit.underlying))
            .map(|unit| (Instrument::Units(unit.underlying.clone()), unit.price)),
    );
    let mut given: BTreeMap<Instrument, Option<f64>> = BTreeMap::new();
    for (instrument, price) in asked {
        match given.get(&instrument) {
            None => {
                given.insert(instrument, price);
            }
            Some(first) if *first == price => {}
            Some(_) => {
                return Err(invalid_commit(format!(
                    "{} has two different prices; give it one",
                    instrument.code()
                )));
            }
        }
    }
    let netted: Vec<(Instrument, i32)> = netted_legs
        .into_iter()
        .map(|(contract, qty)| (contract.into(), qty))
        .chain(
            netted_units
                .into_iter()
                .map(|(symbol, qty)| (Instrument::Units(symbol), qty)),
        )
        .collect();
    if netted.is_empty() {
        return Err(invalid_commit(if request.units.is_empty() {
            "nothing to commit: the legs net to nothing"
        } else {
            "nothing to commit: the legs and units net to nothing"
        }));
    }
    let mut legs: Vec<JobLeg> = Vec::with_capacity(netted.len());
    for (contract, qty) in netted {
        let price = given
            .get(&contract)
            .copied()
            .flatten()
            .map(commit_price)
            .transpose()?;
        legs.push(JobLeg {
            contract,
            qty,
            price,
        });
    }

    // 3. The trades.
    let mut trade_ids: Vec<String> = Vec::new();
    for id in &request.trade_ids {
        if !trade_ids.contains(id) {
            trade_ids.push(id.clone());
        }
    }
    if trade_ids.len() > MAX_COMMIT_TRADES {
        return Err(out_of_range(format!(
            "{} trades is more than the {MAX_COMMIT_TRADES} a commit may name",
            trade_ids.len()
        )));
    }

    // 4. The new trade's name, trimmed; empty means none.
    let new_trade_name = match request.new_trade_name.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(name) => {
            Some(wingspan_core::commit::validate_trade_name(name).map_err(invalid_commit)?)
        }
    };

    // 5 + 6. Prices for legs without one, the plan, and (unless a dry run)
    // the write — all under the source-change lock inside the state.
    let done = state
        .commit_model_legs(
            CommitJob {
                account_id: account.id.clone(),
                legs,
                trade_ids,
                new_trade_name,
                dry_run: request.dry_run,
            },
            |missing| default_prices(state, missing, today),
        )
        .await?;
    Ok(commit_response(&done))
}

/// The price each leg without one is booked at, and where it came from.
///
/// A live contract: its **mark** — `value_now` to the cent (halves away from
/// zero), but only for a contract the snapshot quotes with a mark — an
/// interpolated model value is never written as a fill.
///
/// A contract that expired before `today`: its **settlement**, exactly the
/// value the book itself holds the leg at ([`PricedMarket::settlement`]: a
/// post-settlement quote, else intrinsic against the close recorded for its
/// expiry, else against the current level), to at most 4 decimals (the
/// most a given price may carry). When no level at all is known there is
/// nothing to record and the leg is `commit-unpriced`.
///
/// Units of the underlying: their level now ([`unit_price`]).
fn default_prices(
    state: &AppState,
    instruments: &[Instrument],
    today: NaiveDate,
) -> ApiResult<Vec<(Decimal, dto::CommitPriceSource)>> {
    let priced = state.priced()?;
    let valuation = priced.valuation();
    let mut unpriced: Vec<String> = Vec::new();
    let mut unsettled: Vec<String> = Vec::new();
    let mut prices: Vec<(Decimal, dto::CommitPriceSource)> = Vec::with_capacity(instruments.len());
    for instrument in instruments {
        let contract = match instrument {
            Instrument::Option(contract) => contract,
            Instrument::Units(symbol) => {
                match unit_price(&valuation, symbol) {
                    Some(price) => prices.push((price, dto::CommitPriceSource::Mark)),
                    None => unpriced.push(symbol.clone()),
                }
                continue;
            }
        };
        if wingspan_core::commit::is_expired(contract, today) {
            match priced.settlement(contract) {
                Some(settled) => prices.push((
                    settled.price.max(Decimal::ZERO).round_dp_with_strategy(
                        4,
                        rust_decimal::RoundingStrategy::MidpointAwayFromZero,
                    ),
                    dto::CommitPriceSource::Settlement,
                )),
                None => unsettled.push(contract.to_tos_code()),
            }
            continue;
        }
        let value = valuation.value_now(contract);
        let price = Decimal::from_f64(value)
            .filter(|_| value.is_finite())
            .filter(|_| is_quoted(&priced, contract));
        match price {
            Some(price) => {
                prices.push((
                    price.round_dp_with_strategy(
                        2,
                        rust_decimal::RoundingStrategy::MidpointAwayFromZero,
                    ),
                    dto::CommitPriceSource::Mark,
                ));
            }
            None => unpriced.push(contract.to_tos_code()),
        }
    }
    let active = instruments
        .first()
        .map_or("", |instrument| group_of(instrument.underlying()));
    let mut problems: Vec<String> = Vec::new();
    if !unpriced.is_empty() {
        problems.push(format!(
            "no quote with a mark for {}: give each a price, or wait for the market",
            unpriced.join(", ")
        ));
    }
    if !unsettled.is_empty() {
        problems.push(format!(
            "no settlement value is known for {} (no {active} {} has been seen): give each \
             the price it settled at",
            unsettled.join(", "),
            if is_index(active) { "level" } else { "price" }
        ));
    }
    if problems.is_empty() {
        Ok(prices)
    } else {
        Err(ApiError::new(
            ErrorKind::Unprocessable,
            "commit-unpriced",
            problems.join("; "),
        ))
    }
}

fn commit_response(done: &CommitDone) -> dto::CommitModelResponse {
    use wingspan_core::commit::{FillSide, LineAction};
    let plan = &done.plan;
    dto::CommitModelResponse {
        committed: done.committed,
        account: dto::CommitAccountDto {
            id: done.account.id.clone(),
            name: done.account.name.clone(),
        },
        date: done.today,
        trade: plan.trade.as_ref().map(|trade| dto::CommitTradeDto {
            id: trade.id.clone(),
            name: trade.name.clone(),
            new: trade.is_new,
        }),
        legs: done
            .priced
            .iter()
            .filter_map(|(leg, source)| {
                Some(dto::CommitPricedLegDto {
                    contract: dto::ContractDto::of(leg.contract.as_option()?),
                    qty: leg.qty,
                    price: dto::money(leg.price),
                    price_source: *source,
                })
            })
            .collect(),
        units: done
            .priced
            .iter()
            .filter_map(|(leg, source)| {
                Some(dto::CommitPricedUnitDto {
                    underlying: leg.contract.as_units()?.to_string(),
                    qty: leg.qty,
                    price: dto::money(leg.price),
                    price_source: *source,
                })
            })
            .collect(),
        lines: plan
            .lines
            .iter()
            .map(|line| dto::CommitLineDto {
                action: match line.action {
                    LineAction::Open => "open",
                    LineAction::Close => "close",
                },
                trade_id: line.trade_id.clone(),
                side: match line.side {
                    FillSide::Buy => "buy",
                    FillSide::Sell => "sell",
                },
                qty: line.qty,
                tos_code: line.tos_code.clone(),
                price: dto::money(line.price),
                fees: dto::money(line.fees),
                date: line.date,
            })
            .collect(),
        rows_closed: plan.rows_closed,
        rows_split: plan.rows_split,
        rows_added: plan.rows_added,
        fees: dto::money(plan.fees),
        net_cash: dto::money(
            plan.net_cash
                .round_dp_with_strategy(2, rust_decimal::RoundingStrategy::MidpointAwayFromZero),
        ),
        trades_open: plan.trades_open,
        trades_closed: plan.trades_closed,
    }
}

/// What a source holds, without loading it: the first half of a two-step
/// import. Persists nothing, reloads nothing, publishes nothing — a wrong
/// paste costs the user a glance, not the book they already had.
pub async fn probe_trade_source(
    state: &Arc<AppState>,
    source: SourceRequest,
) -> ApiResult<dto::TradeSourceProbeDto> {
    // Logged at both ends, masked label only: never the request's own
    // `url`/`path` for a sheet, since `SourceRequest`'s `Debug` already
    // masks it.
    tracing::info!(request = ?source, "probe_trade_source: checking the source");
    let started = std::time::Instant::now();
    let report = state.probe_source(&source).await.map_err(|err| {
        tracing::warn!(
            request = ?source,
            elapsed = ?started.elapsed(),
            "probe_trade_source: refused: {err}"
        );
        source_problem(&err)
    })?;
    tracing::info!(
        label = %report.label,
        rows = report.rows,
        legs = report.legs,
        rows_skipped = report.rows_skipped,
        elapsed = ?started.elapsed(),
        "probe_trade_source: done"
    );
    Ok(dto::TradeSourceProbeDto::of(report))
}

/// Import a source: persist it, then apply it like a restart. Nothing of
/// the user's is moved, renamed or deleted — a sheet is fetched over the
/// network on each reload and a CSV file is read where it sits. (The rows
/// that were read are cached under `[market] state_dir` unless `[trades]
/// cache = false`; see [`crate::source::cache`].)
pub async fn set_trade_source(
    state: &Arc<AppState>,
    source: SourceRequest,
) -> ApiResult<dto::TradeSourceDto> {
    tracing::info!(request = ?source, "set_trade_source: importing the source");
    let started = std::time::Instant::now();
    state.set_source(source.clone()).await.map_err(|err| {
        tracing::warn!(
            request = ?source,
            elapsed = ?started.elapsed(),
            "set_trade_source: refused: {err}"
        );
        source_problem(&err)
    })?;
    let answer = trade_source(state);
    tracing::info!(
        label = ?answer.label,
        open_trades = answer.open_trades,
        closed_trades = answer.closed_trades,
        elapsed = ?started.elapsed(),
        "set_trade_source: imported"
    );
    Ok(answer)
}

/// Stop showing these trades. Nothing of the user's sheet or CSV file is
/// touched — see [`AppState::clear_source`].
pub async fn clear_trade_source(state: &Arc<AppState>) -> ApiResult<dto::TradeSourceDto> {
    state
        .clear_source()
        .await
        .map_err(|err| source_problem(&err))?;
    Ok(trade_source(state))
}

/// `err.api_error()` verbatim: [`SourceError`] already carries its own
/// frozen slug and human sentence, so there is nothing left for this layer
/// to add.
#[must_use]
pub fn source_problem(err: &SourceError) -> ApiError {
    err.api_error()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wingspan_marketdata::ExpiryKind;

    #[test]
    fn the_thirty_day_vol_is_read_from_the_expirations_either_side() {
        let today = NaiveDate::from_ymd_opt(2026, 8, 31).unwrap();
        let listed = |entries: &[(i64, &str)]| -> Vec<(i64, String)> {
            let all: Vec<ChainExpiry> = entries
                .iter()
                .map(|(dte, root)| ChainExpiry {
                    expiry: today + chrono::Duration::days(*dte),
                    root: (*root).to_string(),
                    settlement: if *root == "SPX" {
                        Settlement::Am
                    } else {
                        Settlement::Pm
                    },
                    kind: ExpiryKind::Unknown,
                })
                .collect();
            iv_expiries(&all, today)
                .iter()
                .map(|e| (e.dte(today), e.root.clone()))
                .collect()
        };
        let want = |entries: &[(i64, &str)]| -> Vec<(i64, String)> {
            entries
                .iter()
                .map(|(d, r)| (*d, (*r).to_string()))
                .collect()
        };
        let weekly = [
            (1, "SPXW"),
            (18, "SPX"),
            (25, "SPXW"),
            (32, "SPXW"),
            (39, "SPXW"),
        ];
        assert_eq!(listed(&weekly), want(&[(25, "SPXW"), (32, "SPXW")]));
        // Exactly there: alone. PM over AM on one date, whichever is first.
        assert_eq!(
            listed(&[(25, "SPXW"), (30, "SPX"), (30, "SPXW"), (32, "SPXW")]),
            want(&[(30, "SPXW")])
        );
        assert_eq!(
            listed(&[(18, "SPXW"), (18, "SPX"), (46, "SPX")]),
            want(&[(18, "SPXW"), (46, "SPX")])
        );
        // One side only, and nothing inside a week.
        assert_eq!(listed(&[(3, "SPXW"), (46, "SPX")]), want(&[(46, "SPX")]));
        assert_eq!(listed(&[(6, "SPXW")]), want(&[]));
        assert_eq!(listed(&[(7, "SPXW")]), want(&[(7, "SPXW")]));
    }

    #[test]
    fn a_graph_bigger_than_the_screen_is_refused_with_a_sentence() {
        assert_eq!(check_points(MAX_POINTS).unwrap(), MAX_POINTS);
        let refused = check_points(50_000_000).unwrap_err();
        assert_eq!(refused.kind, ErrorKind::Unprocessable);
        assert!(refused.detail.contains("50000000"), "{refused}");
    }

    #[test]
    fn a_date_chrono_could_not_add_is_refused_before_it_gets_there() {
        let today = NaiveDate::from_ymd_opt(2026, 8, 31).unwrap();
        assert!(check_dates(&[GraphDate::Today, GraphDate::Offset(45)], today).is_ok());

        let far = check_dates(&[GraphDate::Offset(96_000_000)], today).unwrap_err();
        assert_eq!(far.kind, ErrorKind::Unprocessable);
        assert!(far.detail.contains("days from today"), "{far}");

        let expiry = GraphDate::Expiry(NaiveDate::MAX);
        assert!(check_dates(&[expiry], today).is_err());

        let many: Vec<GraphDate> = (1..=i64::try_from(MAX_DATES).unwrap() + 1)
            .map(GraphDate::Offset)
            .collect();
        let crowded = check_dates(&many, today).unwrap_err();
        assert!(crowded.detail.contains("dates"), "{crowded}");
    }

    /// A reload fails for the same reason a start-up does: a source that
    /// vanished, was renamed or moved since boot is the user's to fix, not a
    /// server fault.
    #[test]
    fn a_reload_over_a_source_that_vanished_is_a_422_the_user_can_act_on() {
        // A reload fails the way `set_trade_source` does — a CSV Wingspan can
        // no longer parse (moved, emptied, malformed) answers the frozen
        // `invalid-trade-source` slug.
        let err = SourceError::Invalid("that file is gone".to_string());
        let problem = crate::service::source_problem(&err);
        assert_eq!(problem.kind, ErrorKind::Unprocessable);
        assert_eq!(problem.slug, "invalid-trade-source");
        assert!(!problem.detail.is_empty());
    }

    /// [`source_problem`] is `SourceError::api_error()` verbatim — every
    /// variant lands on its own frozen slug and status, byte-identical to
    /// `docs/IPC.md`'s error table.
    #[test]
    fn source_problem_answers_every_frozen_slug() {
        let cases = [
            (
                SourceError::NotShared("not shared".into()),
                ErrorKind::Unprocessable,
                "sheet-not-shared",
            ),
            (
                SourceError::TabNotFound("no such tab".into()),
                ErrorKind::Unprocessable,
                "sheet-tab-not-found",
            ),
            (
                SourceError::Unreachable("timed out".into()),
                ErrorKind::Unprocessable,
                "sheet-unreachable",
            ),
            (
                SourceError::Invalid("bad shape".into()),
                ErrorKind::Unprocessable,
                "invalid-trade-source",
            ),
            (
                SourceError::Internal("cannot write".into()),
                ErrorKind::Internal,
                "internal",
            ),
        ];
        for (err, kind, slug) in cases {
            let problem = crate::service::source_problem(&err);
            assert_eq!(problem.kind, kind, "{slug}");
            assert_eq!(problem.slug, slug);
            assert_eq!(problem.detail, err.detail());
        }
    }
}
