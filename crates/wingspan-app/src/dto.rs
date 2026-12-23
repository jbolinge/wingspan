//! The wire shapes of `docs/IPC.md`, and the code that fills them in.
//!
//! These types exist instead of serializing the domain structs directly for
//! three reasons the contract insists on:
//!
//! * money is a JSON **number** here, while `rust_decimal` serializes a
//!   `Decimal` as a string;
//! * enums are lowercase on the wire (`"put"`, `"pm"`, `"open"`), which the
//!   domain types are not;
//! * the SPA's `types.ts` mirrors this file field for field, so anything that
//!   is not in the contract must not appear (and everything in it must,
//!   including the fields the engine can leave empty).

use std::collections::BTreeMap;
use std::path::PathBuf;

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use wingspan_core::contract::{OptionContract, Right, Settlement};
use wingspan_core::market::{MarketSnapshot, OptionQuote};
use wingspan_core::order::{QuarantineReason, Side};
use wingspan_core::position::{MarkSource, Pnl};
use wingspan_core::reconcile::{ReconStatus, Reconciliation};
use wingspan_core::strategy::Strategy;
use wingspan_core::warning::{Severity, WarningView};
use wingspan_core::{AssembledTrade, TradeStatus};
use wingspan_marketdata::{provider, ChainExpiry, ChainScope, ExpiryKind, GreeksMode};
use wingspan_pricing::displayed;
use wingspan_pricing::greeks::unit_greeks;
use wingspan_pricing::position::{Position, UnitLeg};
use wingspan_pricing::risk_graph::SigmaBands;
use wingspan_pricing::{
    weighted_vega, ContractAnalytics, GreekFlags, GreekOrigin, GreekOrigins, Greeks,
    PricingWarning, RiskGraph,
};

use crate::saved_source::RecentEntry;
use crate::source::{ProbeReport, SourceKind};
use crate::state::{BookState, PricedMarket};

/// `Decimal` -> JSON number. Money never overflows an `f64` at these sizes.
#[must_use]
pub fn money(value: Decimal) -> f64 {
    value.to_f64().unwrap_or_default()
}

fn money_opt(value: Option<Decimal>) -> Option<f64> {
    value.and_then(|v| v.to_f64())
}

fn finite(value: f64) -> Option<f64> {
    value.is_finite().then_some(value)
}

/// Round a money total to cents — see [`closed_totals`].
fn cents(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

// ----------------------------------------------------------- greeks source

/// A displayed greek computed by Wingspan's own model.
pub const GREEKS_COMPUTED: &str = "computed";
/// An aggregate (trade, portfolio, chain) over contracts whose greek came
/// from different places — some Theta Data's, some computed.
pub const GREEKS_MIXED: &str = "mixed";

/// Where each displayed greek came from: `"computed"`, `"thetadata"`, or —
/// on aggregates only — `"mixed"`. Additive since 0.8.0; a client that finds
/// it absent reads "all computed".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct GreeksSourceDto {
    pub delta: &'static str,
    pub gamma: &'static str,
    pub theta: &'static str,
    pub vega: &'static str,
}

impl GreeksSourceDto {
    pub const COMPUTED: Self = Self {
        delta: GREEKS_COMPUTED,
        gamma: GREEKS_COMPUTED,
        theta: GREEKS_COMPUTED,
        vega: GREEKS_COMPUTED,
    };

    /// One contract's flags: `true` is Theta Data's.
    #[must_use]
    pub fn of_flags(flags: GreekFlags) -> Self {
        let name = |flag: bool| {
            if flag {
                provider::THETADATA
            } else {
                GREEKS_COMPUTED
            }
        };
        Self {
            delta: name(flags.delta),
            gamma: name(flags.gamma),
            theta: name(flags.theta),
            vega: name(flags.vega),
        }
    }

    /// An aggregate's origins.
    #[must_use]
    pub fn of_origins(origins: GreekOrigins) -> Self {
        let name = |origin: GreekOrigin| match origin {
            GreekOrigin::Computed => GREEKS_COMPUTED,
            GreekOrigin::Provider => provider::THETADATA,
            GreekOrigin::Mixed => GREEKS_MIXED,
        };
        Self {
            delta: name(origins.delta),
            gamma: name(origins.gamma),
            theta: name(origins.theta),
            vega: name(origins.vega),
        }
    }
}

impl Default for GreeksSourceDto {
    fn default() -> Self {
        Self::COMPUTED
    }
}

// ------------------------------------------------------------------ health

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HealthResponse {
    pub status: &'static str,
    pub version: &'static str,
    /// Is the application state built and answering? Always `true` here —
    /// this route cannot be reached before it is — but the desktop shell
    /// answers the same question while it is still starting up, and the SPA
    /// reads one field either way.
    pub ready: bool,
}

// ------------------------------------------------------------------ market

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SpotDto {
    pub symbol: String,
    pub last: f64,
    /// Day change; `0` when the provider does not report one.
    pub change: f64,
    pub as_of: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SnapshotDto {
    /// When the ladder last ran. A cache-sourced snapshot still stamps *now*
    /// here, so this is a refresh time, never a data age.
    pub as_of: DateTime<Utc>,
    /// Oldest timestamp on the data actually behind the snapshot — the spot
    /// and every quote. This is what the provider pill must age off: a
    /// snapshot served wholly from the cache reads `as_of = now` with a
    /// `data_as_of` days in the past, and a live spot over cached options
    /// reports the cached side, the honest one.
    pub data_as_of: DateTime<Utc>,
    pub spot_source: String,
    pub option_source: String,
    pub degraded: Vec<String>,
    pub spot: Option<SpotDto>,
    /// The levels of the active index's proxied products (XSP) when a
    /// provider gave one; `[]` otherwise. Additive since 0.9.0.
    pub product_spots: Vec<SpotDto>,
    pub quote_count: usize,
    pub market_open: bool,
    /// `true` while the app is looking at a past instant (time travel): the
    /// snapshot is the market *at* that instant, so its age is not
    /// staleness and the pill reads HISTORY. Additive since 0.7.0.
    pub historical: bool,
    /// `[thetadata] greeks` as the app applies it: `"computed"` or
    /// `"thetadata"` (`"computed"` whenever Theta Data is disabled, and in
    /// the demo). The setting, not a promise — which greeks really came from
    /// Theta Data is each aggregate's `greeks_source`. Additive since 0.8.0.
    pub greeks_mode: &'static str,
}

impl SpotDto {
    #[must_use]
    pub fn of(quote: &wingspan_core::market::UnderlyingQuote) -> Self {
        Self {
            symbol: quote.symbol.clone(),
            last: money(quote.last),
            change: quote.change.map(money).unwrap_or_default(),
            as_of: quote.as_of,
        }
    }
}

impl SnapshotDto {
    #[must_use]
    pub fn of(snapshot: &MarketSnapshot, market_open: bool, historical: bool) -> Self {
        let data_as_of = snapshot
            .quotes
            .iter()
            .map(|q| q.as_of)
            .min()
            .map_or(snapshot.spot.as_of, |oldest| {
                oldest.min(snapshot.spot.as_of)
            });
        Self {
            as_of: snapshot.as_of,
            data_as_of,
            spot_source: snapshot.spot_source.clone(),
            option_source: snapshot.option_source.clone(),
            degraded: snapshot.degraded.clone(),
            spot: Some(SpotDto::of(&snapshot.spot)),
            product_spots: snapshot.product_spots.iter().map(SpotDto::of).collect(),
            quote_count: snapshot.quotes.len(),
            market_open,
            historical,
            greeks_mode: GreeksMode::Computed.as_str(),
        }
    }

    /// The greeks setting echoed on the snapshot (see
    /// [`SnapshotDto::greeks_mode`]).
    #[must_use]
    pub fn with_greeks_mode(mut self, mode: GreeksMode) -> Self {
        self.greeks_mode = mode.as_str();
        self
    }
}

// --------------------------------------------------- the active underlying

/// `set_underlying`'s request — `PUT /api/v1/underlyings/active`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SetUnderlyingRequest {
    pub symbol: String,
}

/// `underlyings`, and what `set_underlying` answers. Additive since 0.9.0.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnderlyingsResponse {
    /// The active group: `"SPX"`, `"AAPL"`.
    pub active: String,
    /// What the active group lists, base first: `["SPX","XSP"]`, `["AAPL"]`.
    pub products: Vec<String>,
    /// What the numbers leave out for a stock (early exercise, dividends,
    /// assignment); `null` for an index.
    pub note: Option<String>,
    /// Every group in the whole book, SPX first, then alphabetical. SPX and
    /// the active one are always listed.
    pub underlyings: Vec<BookUnderlyingDto>,
    /// Non-SPX groups switched to, newest first, at most ten.
    pub recent: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BookUnderlyingDto {
    pub symbol: String,
    pub open_trades: usize,
    pub closed_trades: usize,
}

// ------------------------------------------------------------- time travel

/// `time_travel` / `set_time_travel`'s answer: the app's clock and what each
/// control may do. Instants are RFC 3339 UTC, dates New York. See
/// [`crate::travel::describe`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TimeTravel {
    /// A history provider is configured. `false`: the app is live-only and
    /// the control is disabled, with `reason`.
    pub available: bool,
    pub reason: Option<String>,
    /// The history provider name(s), `", "`-joined (`"fixture"` in the demo).
    pub provider: Option<String>,
    pub live: bool,
    /// The app's now: the selected instant while travelling, else the
    /// present.
    pub at: DateTime<Utc>,
    /// The real present (the base clock).
    pub present: DateTime<Utc>,
    /// New York date of `at`.
    pub date: NaiveDate,
    /// First date the history can serve, when it says.
    pub earliest: Option<NaiveDate>,
    /// `date`'s regular session; `None` when the market did not open.
    pub session: Option<TimeSession>,
    pub steps: TimeSteps,
    pub timezone: &'static str,
}

/// One regular session, both ends inclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TimeSession {
    pub open: DateTime<Utc>,
    pub close: DateTime<Utc>,
}

/// Where each step button would land; `None` (JSON `null`) = disabled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct TimeSteps {
    pub minus_1d: Option<DateTime<Utc>>,
    pub minus_1h: Option<DateTime<Utc>>,
    pub minus_15m: Option<DateTime<Utc>>,
    pub plus_15m: Option<DateTime<Utc>>,
    pub plus_1h: Option<DateTime<Utc>>,
    pub plus_1d: Option<DateTime<Utc>>,
}

/// `set_time_travel`'s request: exactly one of `live` (`true`), `at` (RFC
/// 3339), `step` (`-1d` … `+1d`) or `date` (`YYYY-MM-DD`, with an optional
/// New York `time`, `HH:MM`). Strings are parsed by
/// [`crate::travel::target_of`], so a malformed one is a sentence, not a
/// deserialisation error.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct TimeTravelRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
}

/// The `provider` SSE payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderDto {
    pub spot_source: String,
    pub option_source: String,
    pub degraded: Vec<String>,
}

impl ProviderDto {
    #[must_use]
    pub fn of(snapshot: &MarketSnapshot) -> Self {
        Self {
            spot_source: snapshot.spot_source.clone(),
            option_source: snapshot.option_source.clone(),
            degraded: snapshot.degraded.clone(),
        }
    }
}

// ------------------------------------------------------------------ trades

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ContractDto {
    pub underlying: String,
    pub root: String,
    pub expiry: NaiveDate,
    pub settlement: &'static str,
    pub strike: f64,
    pub right: &'static str,
    pub multiplier: u32,
    pub osi: String,
    pub tos_code: String,
}

impl ContractDto {
    #[must_use]
    pub fn of(contract: &OptionContract) -> Self {
        Self {
            underlying: contract.underlying.clone(),
            root: contract.root.clone(),
            expiry: contract.expiry,
            settlement: settlement_name(contract.settlement),
            strike: money(contract.strike),
            right: match contract.right {
                Right::Call => "call",
                Right::Put => "put",
            },
            multiplier: contract.multiplier,
            osi: contract.to_osi(),
            tos_code: contract.to_tos_code(),
        }
    }
}

/// `"am"`/`"pm"` — the wire spelling. The domain enum serialises as
/// `"Am"`/`"Pm"`, which is why nothing here serialises it directly.
#[must_use]
pub fn settlement_name(settlement: Settlement) -> &'static str {
    match settlement {
        Settlement::Am => "am",
        Settlement::Pm => "pm",
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LegDto {
    pub contract: ContractDto,
    pub qty: i32,
    pub avg_cost: Option<f64>,
    pub mark: Option<f64>,
    pub bid: Option<f64>,
    pub ask: Option<f64>,
    /// Our own solved IV, never the provider's hint.
    pub iv: Option<f64>,
    /// Per contract — **not** multiplied by qty. The displayed greeks: Theta
    /// Data's where `greeks_source` says so, else our own.
    pub greeks: Greeks,
    pub dte: i64,
    pub quote_as_of: Option<DateTime<Utc>>,
    pub quote_source: Option<String>,
    /// Which of `greeks` are Theta Data's (`"computed"`/`"thetadata"`).
    /// Additive since 0.8.0.
    pub greeks_source: GreeksSourceDto,
    /// `"SPXW"` when an XSP leg had no quote of its own and was priced from
    /// its proxy; absent otherwise. Additive since 0.9.0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priced_from: Option<&'static str>,
}

/// Additive since 0.6.1: a holding whose contract expired before the
/// valuation date and that no Closed row records — absent from
/// `TradeDto::legs`, valued at its settlement in `value`/`realized`. It is
/// listed so the SPA can model its close (Close + Commit on a model
/// account), which is the only way such a leg is ever written to a file.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExpiredLegDto {
    pub contract: ContractDto,
    pub qty: i32,
    /// `None` for legs contributed by an unmatched order.
    pub avg_cost: Option<f64>,
    /// What the book values one contract at: the settlement ladder's price
    /// (`docs/DOMAIN.md`), an estimate when the trade carries an
    /// `expired_leg_unknown_settlement` warning for it. `None` when there is
    /// no evidence at all — the book then counts it as 0.
    pub settlement: Option<f64>,
}

/// Net units of an underlying a trade holds: shares, or index units.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UnitHoldingDto {
    /// The product: `AAPL`, `SPX`, `XSP`.
    pub underlying: String,
    pub qty: i32,
    /// Per unit, like `mark`.
    pub avg_cost: Option<f64>,
    pub mark: Option<f64>,
    /// Per unit — **not** multiplied by qty — in the group's points: delta 1,
    /// or 0.1 for an XSP unit, and nothing else.
    pub greeks: Greeks,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QuarantinedOrderDto {
    pub raw: String,
    pub reason: String,
    /// The trade that claimed the execution first, when that is why.
    pub claimed_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TradeDto {
    pub id: String,
    pub name: String,
    pub status: &'static str,
    pub opened_on: NaiveDate,
    pub closed_on: Option<NaiveDate>,
    pub dit: i64,
    pub dte: Option<i64>,
    pub structure: String,
    pub cost: f64,
    pub value: f64,
    pub pnl_open: f64,
    pub pnl_total: f64,
    pub pnl_pct: Option<f64>,
    pub realized: f64,
    pub fees: f64,
    pub greeks: Greeks,
    pub weighted_vega: f64,
    /// Where `greeks` (and, through `vega`, `weighted_vega`) came from over
    /// the trade's live legs; `"mixed"` when they disagree. Additive since
    /// 0.8.0.
    pub greeks_source: GreeksSourceDto,
    pub staleness_secs: Option<i64>,
    /// Additive. `true` when at least one unexpired leg has no quote (an XSP
    /// leg: no quote for its SPXW proxy), so `staleness_secs` — the age of
    /// the worst quote that *does* exist — covers only part of the position,
    /// and those legs are valued by the model alone (each also carries a
    /// `missing_quote` warning). `false` on a closed trade.
    pub staleness_partial: bool,
    pub warnings: Vec<WarningView>,
    pub legs: Vec<LegDto>,
    /// The units of the underlying the trade holds. Additive since 0.10.0.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub units: Vec<UnitHoldingDto>,
    /// Additive since 0.6.1: the held contracts that expired before the
    /// valuation date — see [`ExpiredLegDto`]. Empty for most trades.
    pub expired_legs: Vec<ExpiredLegDto>,
    pub quarantined: Vec<QuarantinedOrderDto>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PortfolioStats {
    pub count: usize,
    pub pnl_open: f64,
    pub pnl_total: f64,
    pub greeks: Greeks,
    pub weighted_vega: f64,
    pub weighted_vega_reference: String,
    /// Where `greeks` and `weighted_vega` came from over the set's live legs.
    /// Additive since 0.8.0.
    pub greeks_source: GreeksSourceDto,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TradesResponse {
    pub as_of: DateTime<Utc>,
    /// The active underlying these trades are on. Additive since 0.9.0.
    pub underlying: String,
    pub trades: Vec<TradeDto>,
    pub portfolio_all: PortfolioStats,
    pub warning_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ClosedTotals {
    /// Σ of each trade's `realized` — **pre-fee**, exactly like the per-row
    /// "Realised" column and the sibling `fees` field.
    pub realized: f64,
    pub fees: f64,
    /// Σ of each trade's `pnl_total`, i.e. `realized − fees`. The net figure
    /// the header used to publish (misnamed) as `realized`.
    pub pnl_total: f64,
    pub count: usize,
    pub win_rate: f64,
    pub avg_days_held: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ClosedTradesResponse {
    /// The active underlying these trades are on. Additive since 0.9.0.
    pub underlying: String,
    pub trades: Vec<TradeDto>,
    pub totals: ClosedTotals,
}

// ---------------------------------------------------------- reconciliation

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReconRowDto {
    pub tos_code: String,
    pub statement_qty: i32,
    pub trades_qty: i32,
    pub status: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReconciliationResponse {
    pub statement_as_of: Option<NaiveDate>,
    pub rows: Vec<ReconRowDto>,
    pub note: &'static str,
    /// `null` for a statement-backed book. A Legs book has no account
    /// statement behind it, so `rows` is empty and this carries the honest
    /// sentence instead.
    pub source_note: Option<String>,
}

/// The `source_note` a sheet-sourced book carries in `reconciliation`.
pub const SHEET_SOURCE_NOTE: &str =
    "this book was imported from a Legs sheet; there is no account statement to reconcile against";
/// The `source_note` a CSV-sourced book carries in `reconciliation`.
pub const CSV_SOURCE_NOTE: &str =
    "this book was imported from a Legs CSV; there is no account statement to reconcile against";

impl ReconciliationResponse {
    #[must_use]
    pub fn of(reconciliation: &Reconciliation, source_note: Option<String>) -> Self {
        Self {
            statement_as_of: reconciliation.statement_as_of,
            rows: reconciliation
                .rows
                .iter()
                .map(|row| ReconRowDto {
                    tos_code: row.tos_code.clone(),
                    statement_qty: row.statement_qty,
                    trades_qty: row.trades_qty,
                    status: recon_status(row.status),
                })
                .collect(),
            note: reconciliation.note,
            source_note,
        }
    }
}

#[must_use]
pub fn recon_status(status: ReconStatus) -> &'static str {
    match status {
        ReconStatus::Match => "match",
        ReconStatus::QtyMismatch => "qty_mismatch",
        ReconStatus::Unassigned => "unassigned",
        ReconStatus::Missing => "missing",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WarningsResponse {
    pub warnings: Vec<WarningView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReloadResponse {
    pub reloaded: bool,
    pub trades: usize,
}

// --------------------------------------------------------- trade source

/// `trade_source` (`GET /api/v1/trades/source`) — which book is loaded and
/// how that was decided. Every field is always present (`null` rather than
/// absent), as `docs/IPC.md` freezes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TradeSourceDto {
    pub kind: SourceKind,
    /// Masked; NEVER a full spreadsheet id.
    pub label: Option<String>,
    /// `null` unless the active source is a sheet.
    pub tab: Option<String>,
    /// The CSV's full path when `kind` is `"csv"` (or, transitionally,
    /// `"folder"`); `null` otherwise.
    pub path: Option<PathBuf>,
    pub open_trades: usize,
    pub closed_trades: usize,
    pub legs: usize,
    pub rows_skipped: usize,
    /// When this source was imported (a `set_trade_source` call).
    pub chosen_at: Option<DateTime<Utc>>,
    /// When its bytes were last fetched or read.
    pub fetched_at: Option<DateTime<Utc>>,
    /// `true` when the book on screen came from the cache rather than the
    /// most recent fetch attempt.
    pub stale: bool,
    /// One sentence when the last fetch failed — the previous book stays on
    /// screen, but the trader should still see why a reload did nothing.
    pub detail: Option<String>,
    /// `[trades] poll_secs` when background polling is on; `null` when
    /// refresh is manual `reload` only.
    pub auto_refresh_secs: Option<u64>,
    /// Sources loaded before, most recent first, capped and de-duplicated.
    pub recent: Vec<RecentSourceDto>,
    /// The active source as an account (additive since 0.6.0); `null` for
    /// the demo book or nothing loaded.
    pub account: Option<TradeSourceAccountDto>,
}

/// `trade_source.account`: `{ id, name, kind, writable }` — no floats, so
/// [`TradeSourceDto`] keeps its `Eq`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TradeSourceAccountDto {
    pub id: String,
    pub name: String,
    pub kind: crate::accounts::AccountKind,
    pub writable: bool,
}

// ---------------------------------------------------------------- accounts

/// A model account's fees, as numbers.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct AccountFeesDto {
    pub fee_per_contract: f64,
    pub fee_per_contract_xsp: f64,
    /// Everything but SPX and XSP. Additive since 0.9.0.
    pub fee_per_contract_other: f64,
    /// One share of a stock or ETF. Additive since 0.10.0.
    pub fee_per_share: f64,
}

impl AccountFeesDto {
    #[must_use]
    pub fn of(fees: crate::accounts::Fees) -> Self {
        Self {
            fee_per_contract: money(fees.fee_per_contract),
            fee_per_contract_xsp: money(fees.fee_per_contract_xsp),
            fee_per_contract_other: money(fees.fee_per_contract_other),
            fee_per_share: money(fees.fee_per_share),
        }
    }
}

/// One `accounts` row.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AccountDto {
    pub id: String,
    pub kind: crate::accounts::AccountKind,
    /// The display name (model), the masked sheet label (live) or the
    /// file's basename (import).
    pub name: String,
    /// `accounts/<slug>.csv` (model), the masked label (live) or the full
    /// path (import).
    pub label: String,
    pub tab: Option<String>,
    pub active: bool,
    /// `true` exactly for a model account.
    pub writable: bool,
    pub fees: Option<AccountFeesDto>,
    pub created_at: Option<DateTime<Utc>>,
}

impl AccountDto {
    #[must_use]
    pub fn of(entry: &crate::accounts::Entry) -> Self {
        let model = entry.model.as_ref();
        Self {
            id: entry.id.clone(),
            kind: entry.kind,
            name: entry.name.clone(),
            label: entry.label.clone(),
            tab: entry.tab.clone(),
            active: entry.active,
            writable: model.is_some(),
            fees: model.map(|m| AccountFeesDto::of(m.fees())),
            created_at: model.map(|m| m.created_at),
        }
    }
}

/// `accounts`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AccountsResponse {
    pub accounts: Vec<AccountDto>,
    pub active_id: Option<String>,
    pub default_fees: AccountFeesDto,
}

/// `select_account`'s request.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SelectAccountRequest {
    pub id: String,
}

/// `create_account`'s request — only `name` is required.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct CreateAccountRequest {
    pub name: String,
    #[serde(default)]
    pub fee_per_contract: Option<f64>,
    #[serde(default)]
    pub fee_per_contract_xsp: Option<f64>,
    #[serde(default)]
    pub fee_per_contract_other: Option<f64>,
    #[serde(default)]
    pub fee_per_share: Option<f64>,
    #[serde(default = "yes")]
    pub select: bool,
}

/// `create_account`'s answer.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CreateAccountResponse {
    pub account: AccountDto,
    /// What `select_account` answered; `null` when `select` was false.
    pub trade_source: Option<TradeSourceDto>,
}

/// `update_account`'s request.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct UpdateAccountRequest {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub fee_per_contract: Option<f64>,
    #[serde(default)]
    pub fee_per_contract_xsp: Option<f64>,
    #[serde(default)]
    pub fee_per_contract_other: Option<f64>,
    #[serde(default)]
    pub fee_per_share: Option<f64>,
}

/// `delete_account`'s request (since 0.6.1).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DeleteAccountRequest {
    pub id: String,
}

/// The account `delete_account` deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeletedAccountDto {
    pub id: String,
    pub name: String,
}

/// `delete_account`'s answer: what went, and the trade source after it — an
/// `empty` (or `[trades]` / demo) source when the active account was the one
/// deleted, else the active source unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeleteAccountResponse {
    pub deleted: DeletedAccountDto,
    pub trade_source: TradeSourceDto,
}

// ------------------------------------------------------------------ commit

/// One leg of `commit_model`: a modeled leg plus the price it books at.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct CommitLegDto {
    pub contract: ModelContractDto,
    pub qty: i32,
    /// Absent or `null` = the current mark.
    #[serde(default)]
    pub price: Option<f64>,
}

/// Units of the underlying in `commit_model`, and the price they book at.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct CommitUnitDto {
    pub underlying: String,
    pub qty: i32,
    /// Absent or `null` = the current level, to the cent.
    #[serde(default)]
    pub price: Option<f64>,
}

/// `commit_model`'s request.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct CommitModelRequest {
    /// May be empty when `units` is not.
    pub legs: Vec<CommitLegDto>,
    /// Additive since 0.10.0.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub units: Vec<CommitUnitDto>,
    #[serde(default)]
    pub trade_ids: Vec<String>,
    #[serde(default)]
    pub new_trade_name: Option<String>,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommitAccountDto {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommitTradeDto {
    pub id: String,
    pub name: String,
    pub new: bool,
}

/// Where a leg's price came from: typed by the trader, the current mark of
/// a live contract, or (since 0.6.1) the settlement value the book holds an
/// expired contract at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CommitPriceSource {
    Given,
    Mark,
    Settlement,
}

/// A netted leg and the price it is booked at.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CommitPricedLegDto {
    pub contract: ContractDto,
    pub qty: i32,
    pub price: f64,
    pub price_source: CommitPriceSource,
}

/// Netted units of the underlying and the price they are booked at.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CommitPricedUnitDto {
    pub underlying: String,
    pub qty: i32,
    pub price: f64,
    pub price_source: CommitPriceSource,
}

/// One row closed or added.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CommitLineDto {
    pub action: &'static str,
    pub trade_id: String,
    pub side: &'static str,
    pub qty: u32,
    /// The row's `OCC Symbol`: a TOS option code, or the bare symbol of a
    /// unit row.
    pub tos_code: String,
    pub price: f64,
    pub fees: f64,
    /// The date the row is written with (additive since 0.6.1): the
    /// response's `date`, or the contract's expiry for the close of an
    /// expired one.
    pub date: NaiveDate,
}

/// `commit_model`'s answer, for a dry run and a real commit alike.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CommitModelResponse {
    pub committed: bool,
    pub account: CommitAccountDto,
    pub date: NaiveDate,
    pub trade: Option<CommitTradeDto>,
    pub legs: Vec<CommitPricedLegDto>,
    /// Additive since 0.10.0.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub units: Vec<CommitPricedUnitDto>,
    pub lines: Vec<CommitLineDto>,
    pub rows_closed: usize,
    pub rows_split: usize,
    pub rows_added: usize,
    pub fees: f64,
    pub net_cash: f64,
    pub trades_open: usize,
    pub trades_closed: usize,
}

/// One `recent` entry — enough to show it, never enough to leak the link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecentSourceDto {
    pub kind: SourceKind,
    pub label: String,
    pub tab: Option<String>,
}

impl RecentSourceDto {
    #[must_use]
    pub fn of(entry: &RecentEntry) -> Self {
        Self {
            kind: entry.kind,
            label: entry.label.clone(),
            tab: entry.tab.clone(),
        }
    }
}

/// Open/closed counts inside a `probe_trade_source` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProbeTradesDto {
    pub open: usize,
    pub closed: usize,
}

/// `probe_trade_source` (`POST /api/v1/trades/source/probe`) — what a source
/// holds, without loading it. Persists nothing.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TradeSourceProbeDto {
    pub label: String,
    /// `null` for a CSV source — there is no tab to name.
    pub tab: Option<String>,
    pub columns_found: Vec<String>,
    /// Required columns not found at all — non-empty here means the import
    /// would be refused.
    pub columns_missing: Vec<String>,
    /// Expected columns missing or entirely blank — the import is still
    /// accepted, without cost basis or DIT.
    pub columns_absent: Vec<String>,
    pub columns_ignored: Vec<String>,
    pub rows: usize,
    pub legs: usize,
    pub rows_skipped: usize,
    pub trades: ProbeTradesDto,
    pub warnings: Vec<WarningView>,
    /// Absent unless there is something worth reading before the two-step
    /// commit — never present just to restate the obvious.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl TradeSourceProbeDto {
    #[must_use]
    pub fn of(report: ProbeReport) -> Self {
        Self {
            label: report.label,
            tab: report.tab,
            columns_found: report.columns_found,
            columns_missing: report.columns_missing,
            columns_absent: report.columns_absent,
            columns_ignored: report.columns_ignored,
            rows: report.rows,
            legs: report.legs,
            rows_skipped: report.rows_skipped,
            trades: ProbeTradesDto {
                open: report.trades.open,
                closed: report.trades.closed,
            },
            warnings: report
                .warnings
                .iter()
                .map(wingspan_core::Warning::view)
                .collect(),
            note: report.note,
        }
    }
}

/// The body of `PUT /api/v1/trades/source` and
/// `POST /api/v1/trades/source/probe`:
/// `{ "source": { "kind": "sheet", "url": "…", "tab": "Legs" } }`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TradeSourceRequest {
    pub source: crate::source::SourceRequest,
}

// -------------------------------------------------------------- risk graph

/// `POST /api/v1/risk-graph` — every field nullable so the SPA can send the
/// whole object with its defaults in place.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct RiskGraphRequest {
    pub trade_ids: Vec<String>,
    pub price_range: Option<wingspan_pricing::PriceRange>,
    pub points: Option<usize>,
    pub dates: Option<Vec<wingspan_pricing::GraphDate>>,
    pub vol_shift: f64,
    pub vol_shift_by_expiry: BTreeMap<NaiveDate, f64>,
    pub spot_override: Option<f64>,
    pub include_realized: bool,
    /// The Model tab's scratch legs, drawn as one more position with the id
    /// `"model"` — see [`ModelLegDto`]. Absent (or empty) means none, and the
    /// response is byte-for-byte the one this request drew before the field
    /// existed.
    pub model_legs: Vec<ModelLegDto>,
    /// The Model tab's units of the underlying, in the same `"model"`
    /// position — see [`ModelUnitDto`]. Additive since 0.10.0.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub model_units: Vec<ModelUnitDto>,
}

impl Default for RiskGraphRequest {
    fn default() -> Self {
        Self {
            trade_ids: Vec::new(),
            price_range: None,
            points: None,
            dates: None,
            vol_shift: 0.0,
            vol_shift_by_expiry: BTreeMap::new(),
            spot_override: None,
            include_realized: true,
            model_legs: Vec::new(),
            model_units: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RiskLineDto {
    pub date: NaiveDate,
    pub kind: &'static str,
    /// `t0`, `t+12`, `expiry`, `expiry:2027-02-19` — also the `breakevens` key.
    pub key: String,
    pub label: String,
    pub pnl: Vec<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PerTradeLineDto {
    pub trade_id: String,
    pub date: NaiveDate,
    pub key: String,
    pub pnl: Vec<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct T0GreeksDto {
    pub key: String,
    pub delta: Vec<f64>,
    pub gamma: Vec<f64>,
    pub theta: Vec<f64>,
    pub vega: Vec<f64>,
    pub weighted_vega: Vec<f64>,
    pub weighted_vega_reference: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RiskGraphResponse {
    pub as_of: DateTime<Utc>,
    pub spot: f64,
    pub prices: Vec<f64>,
    pub lines: Vec<RiskLineDto>,
    /// T+0 greeks per price; `null` when the date list has no T+0 line.
    pub t0_greeks: Option<T0GreeksDto>,
    pub per_trade: Vec<PerTradeLineDto>,
    pub breakevens: BTreeMap<String, Vec<f64>>,
    /// On the display range of the `terminal` line.
    pub max_profit_on_range: f64,
    pub max_loss_on_range: f64,
    /// Lognormal P(profit) on the `terminal` line, measured on an internal
    /// analysis axis (independent of `price_range`). `null` — never `0` —
    /// when it cannot be said: no front expiry, a terminal that has already
    /// settled, or no vol.
    pub pop: Option<f64>,
    /// Collapses to `[spot, spot]` when there is no ATM vol to expand it.
    pub sigma_bands: SigmaBands,
    /// `null` when no vol at all was available for the front expiry, or
    /// once the terminal has settled (no time left to measure one over).
    pub front_atm_iv: Option<f64>,
    /// The engine's **live** front expiry (additive): the earliest expiry
    /// among the drawn legs whose settlement instant is still ahead, else the
    /// earliest of all; `null` only with no legs. Between a front leg's
    /// settlement and New York's midnight it is later than an expiry the legs
    /// still hold — the default ladder, the sigma bands and the SPA's presets
    /// all count from it.
    pub front_expiry: Option<NaiveDate>,
    /// Which line `max_profit_on_range`, `max_loss_on_range`, `pop` and
    /// `breakevens["expiry"]` describe (additive): always the live front
    /// expiry's expiration line, `drawn: false` when `dates` did not draw it
    /// and it was priced for the readouts alone. `null` only with no legs.
    pub terminal: Option<TerminalDto>,
    pub warnings: Vec<WarningView>,
}

/// [`RiskGraphResponse::terminal`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TerminalDto {
    /// Always `"expiry"` — its key in `lines` (when drawn) and `breakevens`.
    pub key: String,
    /// The live front expiry (`front_expiry`).
    pub date: NaiveDate,
    /// Always `"expiry"`.
    pub kind: &'static str,
    /// `true` when `lines` holds it.
    pub drawn: bool,
    /// Its breakevens on the PoP's analysis axis — independent of the drawn
    /// range, so one outside the window is still reported.
    pub analysis_breakevens: Vec<f64>,
}

impl RiskGraphResponse {
    #[must_use]
    pub fn of(graph: RiskGraph) -> Self {
        let spot = graph.spot;
        Self {
            as_of: graph.as_of,
            spot,
            prices: graph.prices,
            lines: graph
                .lines
                .iter()
                .map(|line| RiskLineDto {
                    date: line.date,
                    kind: graph_kind(line.kind),
                    key: line.key.clone(),
                    label: line.label.clone(),
                    pnl: line.pnl.clone(),
                })
                .collect(),
            t0_greeks: graph.t0_greeks.map(|g| T0GreeksDto {
                key: g.key,
                delta: g.delta,
                gamma: g.gamma,
                theta: g.theta,
                vega: g.vega,
                weighted_vega: g.weighted_vega,
                weighted_vega_reference: g.weighted_vega_reference,
            }),
            per_trade: graph
                .per_trade
                .iter()
                .map(|curve| PerTradeLineDto {
                    trade_id: curve.trade_id.clone(),
                    date: curve.date,
                    key: curve.key.clone(),
                    pnl: curve.pnl.clone(),
                })
                .collect(),
            breakevens: graph.breakevens,
            max_profit_on_range: graph.max_profit_on_range,
            max_loss_on_range: graph.max_loss_on_range,
            pop: graph.pop.and_then(finite),
            // The SPA reads these two unconditionally, so they are never null:
            // a degenerate band is honest (nothing to expand it with) where a
            // missing field would be a crash.
            sigma_bands: graph.sigma_bands.unwrap_or(SigmaBands {
                one: [spot, spot],
                two: [spot, spot],
            }),
            front_atm_iv: graph.front_atm_iv.and_then(finite),
            front_expiry: graph.front_expiry,
            terminal: graph.terminal.map(|t| TerminalDto {
                key: t.key,
                date: t.date,
                kind: graph_kind(t.kind),
                drawn: t.drawn,
                analysis_breakevens: t.analysis_breakevens,
            }),
            warnings: graph.warnings.iter().map(pricing_warning).collect(),
        }
    }
}

#[must_use]
pub fn graph_kind(kind: wingspan_pricing::GraphKind) -> &'static str {
    match kind {
        wingspan_pricing::GraphKind::T0 => "t0",
        wingspan_pricing::GraphKind::TPlus => "tplus",
        wingspan_pricing::GraphKind::Expiry => "expiry",
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct WhatIfRequest {
    pub trade_ids: Vec<String>,
    pub price: f64,
    pub date: NaiveDate,
    #[serde(default)]
    pub vol_shift: f64,
    #[serde(default = "yes")]
    pub include_realized: bool,
    /// The Model tab's scratch legs, priced at today's mark — see
    /// [`ModelLegDto`]. Absent means none.
    #[serde(default)]
    pub model_legs: Vec<ModelLegDto>,
    /// Additive since 0.10.0.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_units: Vec<ModelUnitDto>,
    /// Per-expiry vol shifts added on top of `vol_shift` for the legs on
    /// that expiry — exactly [`RiskGraphRequest::vol_shift_by_expiry`]'s
    /// shape and meaning (additive since 0.5.1). Absent or `null` means
    /// none; an empty map is not serialised, so a request without it
    /// round-trips byte for byte.
    #[serde(
        default,
        deserialize_with = "null_is_empty",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub vol_shift_by_expiry: BTreeMap<NaiveDate, f64>,
}

fn yes() -> bool {
    true
}

/// `null` is the empty map, like an absent field.
fn null_is_empty<'de, D>(deserializer: D) -> Result<BTreeMap<NaiveDate, f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<BTreeMap<NaiveDate, f64>>::deserialize(deserializer).map(Option::unwrap_or_default)
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WhatIfResponse {
    pub pnl: f64,
    pub greeks: Greeks,
}

// --------------------------------------------------------------- portfolio

/// `portfolio`'s request: the selected trade ids, plus the Model tab's
/// scratch legs. `ids: []` with no model is the **empty** set here (the
/// whole book for `risk_graph`/`what_if`); with model legs it is the model
/// alone — the header greeks of what the Model ticket would add — the rule
/// `service::positions_with_model` gives all three commands.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct PortfolioRequest {
    #[serde(default)]
    pub ids: Vec<String>,
    #[serde(default)]
    pub model_legs: Vec<ModelLegDto>,
    /// Additive since 0.10.0.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_units: Vec<ModelUnitDto>,
}

// ------------------------------------------------------------------- model

/// A contract the SPA names: `ContractDto` minus the fields derived from the
/// rest (`osi`, `tos_code`). Unknown keys are ignored rather than refused, so
/// the SPA can send a whole `ContractDto` it took off a chain row as is.
///
/// Only the *shape* is checked here; whether the contract is one the engine
/// will price (the configured underlying, a sane strike, an unexpired date)
/// is `service::model_contract`'s job, because it needs the valuation date.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct ModelContractDto {
    /// Defaults to the configured underlying.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub underlying: Option<String>,
    pub root: String,
    pub expiry: NaiveDate,
    pub settlement: SettlementDto,
    pub strike: f64,
    pub right: RightDto,
    /// Defaults to 100 (SPX).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multiplier: Option<u32>,
}

impl ModelContractDto {
    /// The request shape of a contract the engine already knows — what the
    /// contract dump and the tests build their model legs from.
    #[must_use]
    pub fn of(contract: &OptionContract) -> Self {
        Self {
            underlying: Some(contract.underlying.clone()),
            root: contract.root.clone(),
            expiry: contract.expiry,
            settlement: match contract.settlement {
                Settlement::Am => SettlementDto::Am,
                Settlement::Pm => SettlementDto::Pm,
            },
            strike: money(contract.strike),
            right: match contract.right {
                Right::Call => RightDto::Call,
                Right::Put => RightDto::Put,
            },
            multiplier: Some(contract.multiplier),
        }
    }
}

/// `"am"` / `"pm"` on the wire, as [`ContractDto`] writes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SettlementDto {
    Am,
    Pm,
}

/// `"call"` / `"put"` on the wire, as [`ContractDto`] writes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RightDto {
    Call,
    Put,
}

/// One modeled leg: a contract and a signed whole quantity (+ long, − short).
///
/// Priced **at the current mark** — its entry price is today's model value,
/// so its P&L is zero today at spot and the `t0`-equals-`pnl_total`
/// invariant survives the model being drawn. `qty` is an `i32` so a
/// fractional quantity is refused by serde before any code runs.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct ModelLegDto {
    pub contract: ModelContractDto,
    pub qty: i32,
}

/// Modeled units of the underlying itself: shares of a stock, or index
/// units (1 delta). Entered at the current level, as a leg is at its mark.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ModelUnitDto {
    /// A product of the active group: `AAPL`; `SPX` or `XSP`.
    pub underlying: String,
    pub qty: i32,
}

/// `set_model_contracts`'s request: the **complete** set of contracts the
/// Model tab holds legs in. An empty list clears the extras.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct SetModelContractsRequest {
    pub contracts: Vec<ModelContractDto>,
}

/// What registering the modeled contracts achieved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SetModelContractsResponse {
    /// Distinct contracts now in the extra quote universe.
    pub contracts: usize,
    /// How many of them the snapshot now holds a priced quote for.
    pub quoted: usize,
    /// TOS codes of the rest — each will be priced off a neighbouring
    /// strike's vol, with a `missing_quote` warning on the graph.
    pub missing: Vec<String>,
    /// Whether the refresh this call ran finished in time and succeeded.
    pub refreshed: bool,
    /// One sentence when it did not (the extras stay registered either way,
    /// and the next scheduled refresh quotes them).
    pub detail: Option<String>,
}

/// `model_orders`'s request: the Model tab's legs, exactly as `portfolio`
/// and `risk_graph` carry them — and refused by the same rules.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct ModelOrdersRequest {
    #[serde(default)]
    pub model_legs: Vec<ModelLegDto>,
    /// Additive since 0.10.0.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_units: Vec<ModelUnitDto>,
}

/// One leg of a [`TosOrderDto`]: the *whole order's* signed quantity (the
/// side flipped in, the order quantity multiplied in) — what TOS itself would
/// parse back out of the line.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TosOrderLegDto {
    pub contract: ContractDto,
    pub qty: i32,
}

/// One order the modeled legs break into, as a line to paste into
/// thinkorswim. `strategy` and `side` are the domain enums, whose serde form
/// is already the snake_case the wire wants (`"iron_condor"`, `"sell"`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TosOrderDto {
    pub strategy: Strategy,
    pub side: Side,
    /// Order quantity, `> 0`; the line writes it `+n`/`-n` by side.
    pub qty: u32,
    /// The order string itself:
    /// `SELL -1 IRON CONDOR SPX 100 16 OCT 26 [AM] 7600/7700/6900/6800 CALL/PUT @9.85 LMT`.
    pub line: String,
    /// The per-unit limit written after `@`, side-relative — a credit sold
    /// and a debit bought both read positive. `None` when some leg has no
    /// finite value, and then the line carries no `@… LMT` clause at all.
    pub net_price: Option<f64>,
    pub legs: Vec<TosOrderLegDto>,
    /// TOS codes of the legs the snapshot does not quote with a mark: their
    /// value — and so the limit — is modeled off a neighbouring strike's vol.
    /// The same rule `missing_quote` and `set_model_contracts`'s `missing`
    /// follow. Usually empty.
    pub unquoted: Vec<String>,
}

/// An order for modeled shares, as a line to paste into thinkorswim.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StockOrderDto {
    pub side: Side,
    /// Shares, `> 0`.
    pub qty: u32,
    pub symbol: String,
    /// The limit written after `@`; `None` with no finite level, and then the
    /// line carries no `@… LMT`.
    pub price: Option<f64>,
    /// `BUY +100 AAPL @343.50 LMT`
    pub line: String,
}

/// `model_orders`'s answer. `text` is every `line`, options then shares, each
/// newline-terminated — what "Copy all" puts on the clipboard; `""` when
/// there are no orders.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelOrdersResponse {
    pub orders: Vec<TosOrderDto>,
    /// Additive since 0.10.0.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stock_orders: Vec<StockOrderDto>,
    /// What has no order line, one sentence each (index units); never in
    /// `text`. Additive since 0.10.0.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    pub text: String,
}

// ------------------------------------------------------------------- chain

/// One listed expiration: identified by the pair `(expiry, root)`, because a
/// third Friday lists both `SPX`/AM and `SPXW`/PM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChainExpiryDto {
    pub expiry: NaiveDate,
    /// Calendar days from the market date; 0 on expiry day.
    pub dte: i64,
    pub root: String,
    pub settlement: &'static str,
    /// An open set — `daily`, `weekly`, `monthly`, `quarterly`, `eom`,
    /// `unknown` today; a client renders a value it does not know.
    pub kind: &'static str,
}

impl ChainExpiryDto {
    #[must_use]
    pub fn of(expiry: &ChainExpiry, today: NaiveDate) -> Self {
        Self {
            expiry: expiry.expiry,
            dte: expiry.dte(today),
            root: expiry.root.clone(),
            settlement: settlement_name(expiry.settlement),
            kind: expiry_kind(expiry.kind),
        }
    }
}

/// The wire name of an [`ExpiryKind`]. Spelled out rather than serialised so
/// a new variant is a compile error here, not a silent new string in the SPA.
#[must_use]
pub fn expiry_kind(kind: ExpiryKind) -> &'static str {
    match kind {
        ExpiryKind::Daily => "daily",
        ExpiryKind::Weekly => "weekly",
        ExpiryKind::Monthly => "monthly",
        ExpiryKind::Quarterly => "quarterly",
        ExpiryKind::Eom => "eom",
        ExpiryKind::Unknown => "unknown",
    }
}

/// `chain_expirations`' optional request (additive since 0.9.0).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct ChainExpirationsRequest {
    /// The active underlying or a product of it (`XSP`); absent ⇒ the active
    /// underlying.
    #[serde(default)]
    pub underlying: Option<String>,
}

/// `chain_expirations` — `GET /api/v1/chain/expirations[?underlying=XSP]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChainExpirationsResponse {
    /// When this list was fetched (a cached answer keeps its fetch time).
    pub as_of: DateTime<Utc>,
    /// The provider that answered.
    pub source: String,
    pub underlying: String,
    /// `true` when a re-fetch failed and this is the previous answer.
    pub stale: bool,
    /// Every provider skipped or failed on the way, one sentence each.
    pub degraded: Vec<String>,
    /// Sorted by `expiry`, then root (`SPX` before `SPXW`); unexpired only.
    pub expirations: Vec<ChainExpiryDto>,
}

/// `option_chain`'s request — `POST /api/v1/chain`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct OptionChainRequest {
    pub expiry: NaiveDate,
    pub root: String,
    /// `"near"` (the default, and the only behaviour before 0.4.7): the
    /// strikes a per-symbol provider is asked for stop at the window around
    /// spot. `"all"`: every strike the provider lists — what the Model tab
    /// sends while its **All** strikes button is pressed. Additive; a client
    /// that omits it gets `near`.
    #[serde(default)]
    pub scope: ChainScope,
    /// The chain's underlying (additive since 0.5.0). Absent ⇒ the active
    /// one. `"XSP"` (while SPX is active) is XSP's own chain on root `XSP`;
    /// `SPXW` is accepted as an alias of that root, and an AM root is a
    /// `bad-request`, since XSP has none. When no provider has XSP quotes the
    /// answer is the SPXW chain ÷ 10, marked
    /// [`OptionChainResponse::priced_from`]. Anything other than the active
    /// underlying or a product of it is a `bad-request`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub underlying: Option<String>,
}

/// One side of one strike of the chain.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChainQuoteDto {
    pub contract: ContractDto,
    pub bid: Option<f64>,
    pub ask: Option<f64>,
    /// `null` means unpriceable: the SPA shows "—" and refuses to model it.
    pub mark: Option<f64>,
    pub last: Option<f64>,
    /// OUR solved IV; `null` when the solve failed.
    pub iv: Option<f64>,
    /// The provider's own IV — diagnostics only, never used for pricing.
    pub iv_hint: Option<f64>,
    /// OUR per-contract greeks; `null` whenever `iv` is. In the **chain
    /// underlying's own points**: on an SPX chain the units of `Leg.greeks`;
    /// on an XSP chain the XSP option's own (delta as SPX's, gamma × 10,
    /// theta and vega ÷ 10). Position, ticket and risk-graph greeks are
    /// SPX-point exposure instead, where an XSP leg is 0.1 × its SPXW
    /// proxy's — against these own-terms greeks that is delta × 0.1, gamma
    /// × 0.01, theta × 1 and vega × 1.
    pub greeks: Option<Greeks>,
    /// `null` on an XSP chain built from the proxy: those numbers are the
    /// SPX contract's.
    pub volume: Option<u64>,
    pub open_interest: Option<u64>,
    pub quote_as_of: DateTime<Utc>,
    /// Which of `greeks` are Theta Data's; `null` exactly when `greeks` is.
    /// Additive since 0.8.0.
    pub greeks_source: Option<GreeksSourceDto>,
}

/// One strike: the call on the left, the put on the right. Either side may
/// be `null` — a strike the provider listed with only one side quoted is
/// still a row.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChainRowDto {
    pub strike: f64,
    pub call: Option<ChainQuoteDto>,
    pub put: Option<ChainQuoteDto>,
}

/// `option_chain` — every strike of one `(expiry, root)`, with our own IVs
/// and greeks.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OptionChainResponse {
    pub as_of: DateTime<Utc>,
    pub source: String,
    pub stale: bool,
    pub degraded: Vec<String>,
    pub underlying: String,
    /// The current snapshot's spot — the chain never has one of its own, so
    /// the chain, the positions table and the graph share one level.
    pub spot: f64,
    pub expiry: NaiveDate,
    pub root: String,
    pub settlement: &'static str,
    pub dte: i64,
    /// The book's calibrated forward for this expiry — what the IVs below
    /// were solved against.
    pub forward: f64,
    /// Ascending by strike.
    pub rows: Vec<ChainRowDto>,
    /// Model-side only: `iv_solve_failed` / `iv_clamped`, keyed to a
    /// contract.
    pub warnings: Vec<WarningView>,
    /// The chain's greeks' origins, merged over every side with greeks
    /// ([`chain_greeks_source`]). Additive since 0.8.0.
    pub greeks_source: GreeksSourceDto,
    /// `"SPXW"` when an XSP chain was built from the proxy's (÷ 10); absent
    /// otherwise. Additive since 0.9.0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priced_from: Option<&'static str>,
}

impl ChainQuoteDto {
    /// One chain contract: the provider's prices beside our analytics.
    #[must_use]
    pub fn of(quote: &OptionQuote, analytics: &ContractAnalytics) -> Self {
        Self {
            contract: ContractDto::of(&quote.contract),
            bid: money_opt(quote.bid),
            ask: money_opt(quote.ask),
            mark: analytics.mark.and_then(finite),
            last: money_opt(quote.last),
            iv: analytics.iv.and_then(finite),
            iv_hint: quote.iv_hint.and_then(finite),
            greeks: analytics.greeks,
            volume: quote.volume,
            open_interest: quote.open_interest,
            quote_as_of: quote.as_of,
            greeks_source: analytics
                .greeks
                .map(|_| GreeksSourceDto::of_flags(analytics.greeks_source)),
        }
    }
}

/// A chain's `greeks_source`: each greek's origin merged over every contract
/// whose greeks were solved; all computed when none was.
#[must_use]
pub fn chain_greeks_source(analytics: &[ContractAnalytics]) -> GreeksSourceDto {
    analytics
        .iter()
        .filter(|a| a.greeks.is_some())
        .map(|a| GreekOrigins::of(a.greeks_source))
        .reduce(GreekOrigins::merge)
        .map_or(GreeksSourceDto::COMPUTED, GreeksSourceDto::of_origins)
}

/// Fold a chain's quotes (sorted by contract, one per contract) and their
/// analytics (one per quote, same order) into strike rows, ascending.
///
/// Keyed on the `Decimal` strike, never the `f64`, so a call and a put at the
/// same strike always meet on one row.
#[must_use]
pub fn chain_rows(quotes: &[OptionQuote], analytics: &[ContractAnalytics]) -> Vec<ChainRowDto> {
    let mut rows: BTreeMap<Decimal, ChainRowDto> = BTreeMap::new();
    for (quote, analytics) in quotes.iter().zip(analytics) {
        let strike = quote.contract.strike;
        let row = rows.entry(strike).or_insert_with(|| ChainRowDto {
            strike: money(strike),
            call: None,
            put: None,
        });
        let side = match quote.contract.right {
            Right::Call => &mut row.call,
            Right::Put => &mut row.put,
        };
        *side = Some(ChainQuoteDto::of(quote, analytics));
    }
    rows.into_values().collect()
}

// -------------------------------------------------------- underlying stats

/// `underlying_stats`' optional request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct UnderlyingStatsRequest {
    /// The active underlying or a product of it (`XSP`); absent ⇒ the active
    /// underlying.
    #[serde(default)]
    pub underlying: Option<String>,
}

/// `underlying_stats` — `GET /api/v1/underlying/stats[?underlying=XSP]`: what
/// the Model tab's underlying row shows beside the price. Whatever is not
/// available is `null`. Additive since 0.10.0.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UnderlyingStats {
    pub underlying: String,
    /// The market snapshot's instant.
    pub as_of: DateTime<Utc>,
    /// `null` together with `high`, `low` and `session`.
    pub open: Option<f64>,
    pub high: Option<f64>,
    pub low: Option<f64>,
    /// The New York date the range is of; not today's when the market is
    /// closed.
    pub session: Option<NaiveDate>,
    /// Our at-the-money implied vol at `iv_days` calendar days. Not VIX.
    pub iv: Option<f64>,
    pub iv_days: u32,
    /// The one or two expirations `iv` was read or interpolated from; empty
    /// when it is `null`.
    pub iv_expiries: Vec<NaiveDate>,
    pub iv_source: Option<String>,
}

// ------------------------------------------------------------- assembly

/// A model warning in the API's flat warning shape.
#[must_use]
pub fn pricing_warning(warning: &PricingWarning) -> WarningView {
    let (code, severity, contract) = match warning {
        PricingWarning::IvSolveFailed { contract, .. } => {
            ("iv_solve_failed", Severity::Warn, Some(contract.clone()))
        }
        PricingWarning::IvClamped { contract, .. } => {
            ("iv_clamped", Severity::Warn, Some(contract.clone()))
        }
        PricingWarning::MissingQuote { contract } => {
            ("missing_quote", Severity::Warn, Some(contract.clone()))
        }
        PricingWarning::VolFallback { contract, .. } => {
            ("vol_fallback", Severity::Info, Some(contract.clone()))
        }
        PricingWarning::VolInterpolated { contract, .. } => {
            ("vol_interpolated", Severity::Info, Some(contract.clone()))
        }
        PricingWarning::ForwardFallback { .. } => ("forward_fallback", Severity::Info, None),
        PricingWarning::MarkFromLast { contract, .. } => {
            ("mark_from_last", Severity::Info, Some(contract.clone()))
        }
        PricingWarning::AtmVolFallback { .. } => ("atm_vol_fallback", Severity::Info, None),
        PricingWarning::StaleGraphDate { .. } => ("stale_graph_date", Severity::Info, None),
    };
    WarningView {
        severity,
        code,
        message: warning.to_string(),
        trade_id: None,
        contract,
    }
}

/// Build one trade's API object.
///
/// `reference_dte` is the table's (whole set's) weighted-vega reference — see
/// [`vega_reference_dte`] — so the row is measured against the same `REF_DTE`
/// as every other row, not against its own front expiry.
#[must_use]
pub fn trade_dto(
    assembled: &AssembledTrade,
    position: &Position,
    priced: &PricedMarket,
    params: &wingspan_pricing::PricingParams,
    reference_dte: f64,
    today: NaiveDate,
) -> TradeDto {
    let marks = priced.marks(today);
    let pnl: Pnl = assembled.position.pnl(&marks);
    let valuation = priced.valuation();
    let provider = priced.provider_greeks.as_ref();
    // The displayed greeks: Theta Data's where `provider` carries them,
    // otherwise exactly the model's (`None` is bit-for-bit the old path).
    let (mut greeks, origins) = priced.market.position_greeks_with(&position.legs, provider);
    if !position.units.is_empty() {
        greeks += unit_greeks(&position.units);
    }
    let (weighted_vega, _) = displayed::displayed_weighted_vega_with_reference(
        &valuation,
        &position.legs,
        reference_dte,
        params.weighted_vega.exponent,
        provider,
    );

    let mut legs = Vec::with_capacity(assembled.position.legs.len());
    let mut worst_staleness: Option<i64> = None;
    let mut staleness_partial = false;
    for leg in &assembled.position.legs {
        // In the leg's own terms: an XSP leg priced through its SPXW proxy
        // shows the proxy's bid/ask ÷ 10.
        let quote = priced.quote_for(&leg.contract);
        let quote = quote.as_deref();
        let (analytics, flags) = priced.market.leg_analytics_with(
            &wingspan_pricing::PositionLeg {
                contract: leg.contract.clone(),
                qty: leg.qty,
                multiplier: leg.contract.multiplier,
                avg_cost: leg.avg_cost,
            },
            provider,
        );
        if let Some(quote) = quote {
            let age = (priced.snapshot.as_of - quote.as_of).num_seconds().max(0);
            worst_staleness = Some(worst_staleness.map_or(age, |w: i64| w.max(age)));
        } else if is_live(&valuation, &leg.contract) {
            staleness_partial = true;
        }
        legs.push(LegDto {
            contract: ContractDto::of(&leg.contract),
            qty: leg.qty,
            avg_cost: money_opt(leg.avg_cost),
            mark: marks.mark(&leg.contract).and_then(|m| m.to_f64()),
            bid: quote.and_then(|q| money_opt(q.bid)),
            ask: quote.and_then(|q| money_opt(q.ask)),
            iv: finite(analytics.iv),
            greeks: analytics.greeks,
            dte: (leg.contract.expiry - today).num_days(),
            quote_as_of: quote.map(|q| q.as_of),
            quote_source: quote.map(|_| priced.snapshot.option_source.clone()),
            greeks_source: GreeksSourceDto::of_flags(flags),
            priced_from: priced.priced_from(&leg.contract),
        });
    }

    let contracts: Vec<&OptionContract> = assembled
        .position
        .legs
        .iter()
        .map(|l| &l.contract)
        .collect();
    let mut warnings: Vec<WarningView> = assembled
        .warnings
        .iter()
        .chain(pnl.warnings.iter())
        .map(wingspan_core::Warning::view)
        .collect();
    let market_views = priced
        .market
        .warnings
        .iter()
        .flat_map(|w| leg_pricing_warnings(priced, w, contracts.iter().copied()));
    for mut view in market_views.chain(held_leg_warnings(priced, contracts.iter().copied())) {
        view.trade_id = Some(assembled.trade.id.clone());
        if !warnings.contains(&view) {
            warnings.push(view);
        }
    }

    TradeDto {
        id: assembled.trade.id.clone(),
        name: assembled.trade.name.clone(),
        status: match assembled.trade.status {
            TradeStatus::Open => "open",
            TradeStatus::Closed => "closed",
        },
        opened_on: assembled.trade.opened_on,
        closed_on: assembled.trade.closed_on,
        dit: assembled.position.dit,
        dte: assembled.position.dte,
        structure: assembled.position.structure.clone(),
        cost: money(pnl.cost_basis),
        value: money(pnl.value),
        pnl_open: money(pnl.open),
        pnl_total: money(pnl.total),
        pnl_pct: money_opt(pnl.pct),
        realized: money(pnl.realized),
        fees: money(pnl.fees),
        greeks,
        weighted_vega,
        greeks_source: GreeksSourceDto::of_origins(origins),
        staleness_secs: worst_staleness,
        staleness_partial,
        warnings,
        legs,
        units: unit_dtos(position, &marks),
        expired_legs: expired_leg_dtos(assembled, |contract| {
            priced.settlement(contract).and_then(|s| s.price.to_f64())
        }),
        quarantined: quarantined_dtos(assembled),
    }
}

fn unit_dtos(position: &Position, marks: &dyn MarkSource) -> Vec<UnitHoldingDto> {
    position
        .units
        .iter()
        .map(|unit| UnitHoldingDto {
            underlying: unit.underlying.clone(),
            qty: unit.qty,
            avg_cost: money_opt(unit.avg_cost),
            mark: money_opt(marks.unit_mark(&unit.underlying)),
            greeks: unit_greeks(&[UnitLeg {
                qty: 1,
                ..unit.clone()
            }]),
        })
        .collect()
}

/// The trade's expired, unrecorded holdings, each with the settlement
/// `settled` says the book values it at.
fn expired_leg_dtos(
    assembled: &AssembledTrade,
    settled: impl Fn(&OptionContract) -> Option<f64>,
) -> Vec<ExpiredLegDto> {
    assembled
        .position
        .expired_legs
        .iter()
        .map(|leg| ExpiredLegDto {
            contract: ContractDto::of(&leg.contract),
            qty: leg.qty,
            avg_cost: money_opt(leg.avg_cost),
            settlement: settled(&leg.contract),
        })
        .collect()
}

/// A [`MarkSource`] that knows nothing — the market on a first run with no
/// network and no cached snapshot.
///
/// `Position::pnl` already treats a missing mark as "unchanged since entry"
/// rather than zero, so a book valued through this reports its own cost basis
/// and `pnl_open = 0` instead of a fabricated loss.
struct NoMarks;

impl MarkSource for NoMarks {
    fn mark(&self, _contract: &OptionContract) -> Option<Decimal> {
        None
    }
}

/// One trade's API object built with **no market at all**.
///
/// Only sound for a trade whose netted position holds no open leg and no
/// units of the underlying: its P&L is
/// banked, and the greeks of nothing are zero, so every field below is the same
/// number a live snapshot would have produced. `GET /api/v1/trades/closed` uses
/// it so a banked history is not withheld behind a 503 that only a quote could
/// clear; the caller checks the precondition and keeps the 503 when a closed
/// trade still holds something (which is itself a `closed_trade_has_open_legs`
/// warning).
///
/// Expired legs are the one loose end, and they behave here exactly as they do
/// with a snapshot that has no settlement print: valued at zero, each with its
/// own `expired_leg_unknown_settlement` warning.
#[must_use]
pub fn banked_trade_dto(assembled: &AssembledTrade) -> TradeDto {
    let pnl: Pnl = assembled.position.pnl(&NoMarks);
    TradeDto {
        id: assembled.trade.id.clone(),
        name: assembled.trade.name.clone(),
        status: match assembled.trade.status {
            TradeStatus::Open => "open",
            TradeStatus::Closed => "closed",
        },
        opened_on: assembled.trade.opened_on,
        closed_on: assembled.trade.closed_on,
        dit: assembled.position.dit,
        dte: assembled.position.dte,
        structure: assembled.position.structure.clone(),
        cost: money(pnl.cost_basis),
        value: money(pnl.value),
        pnl_open: money(pnl.open),
        pnl_total: money(pnl.total),
        pnl_pct: money_opt(pnl.pct),
        realized: money(pnl.realized),
        fees: money(pnl.fees),
        greeks: Greeks::default(),
        weighted_vega: 0.0,
        greeks_source: GreeksSourceDto::COMPUTED,
        // Nothing here came from a quote, so there is no quote to be stale.
        staleness_secs: None,
        staleness_partial: false,
        warnings: assembled
            .warnings
            .iter()
            .chain(pnl.warnings.iter())
            .map(wingspan_core::Warning::view)
            .collect(),
        legs: Vec::new(),
        units: Vec::new(),
        // No market, so no settlement evidence: each is counted at 0 (and
        // warned about), which `settlement: null` says.
        expired_legs: expired_leg_dtos(assembled, |_| None),
        quarantined: quarantined_dtos(assembled),
    }
}

fn quarantined_dtos(assembled: &AssembledTrade) -> Vec<QuarantinedOrderDto> {
    assembled
        .position
        .quarantined_orders
        .iter()
        .map(|q| QuarantinedOrderDto {
            raw: q.raw.clone(),
            reason: match &q.reason {
                QuarantineReason::DuplicateExecutionClaim { claimed_by } => {
                    format!("execution already claimed by {claimed_by}")
                }
                QuarantineReason::Other { detail } => detail.clone(),
            },
            claimed_by: match &q.reason {
                QuarantineReason::DuplicateExecutionClaim { claimed_by } => {
                    Some(claimed_by.clone())
                }
                QuarantineReason::Other { .. } => None,
            },
        })
        .collect()
}

/// The views of one market-side pricing warning that concern `legs`.
///
/// Market warnings (forward calibration, IV solve) are keyed by the *quoted*
/// contract. A leg matches its own code directly; an XSP leg **priced through
/// its proxy** ([`PricedMarket::is_proxy_priced`]) also matches its SPXW
/// [pricing proxy](OptionContract::pricing_proxy), and the view is then re-keyed to the leg's own code and says which quote it came
/// through — `XSP261218P650: implied vol not solved (…) (via SPXW261218P6500)`
/// — so a bad proxy quote flags the XSP trade priced off it, under the
/// contract the user holds.
pub fn leg_pricing_warnings<'a>(
    priced: &PricedMarket,
    warning: &PricingWarning,
    legs: impl IntoIterator<Item = &'a OptionContract>,
) -> Vec<WarningView> {
    let Some(quoted) = warning.contract() else {
        return Vec::new();
    };
    let mut out: Vec<WarningView> = Vec::new();
    for leg in legs {
        let own = leg.to_tos_code();
        let view = if own == quoted {
            pricing_warning(warning)
        } else if leg.is_proxied()
            && leg.proxy_contract().to_tos_code() == quoted
            && priced.is_proxy_priced(leg)
        {
            via_proxy(warning, &own, quoted)
        } else {
            continue;
        };
        if !out.contains(&view) {
            out.push(view);
        }
    }
    out
}

/// How each held contract is priced, as warnings keyed by the contract's
/// **own** code — what [`trade_dto`] adds to a row and the Data health list
/// adds to the book's.
///
/// For every contract not yet settled at the snapshot instant (`t > 0`):
///
/// * `missing_quote` (warn) when the snapshot has no quote for it — for an
///   XSP contract, none for its SPXW proxy either — so its mark is the model's
///   value alone;
/// * `vol_fallback` (info) when it is priced off a neighbouring contract's
///   vol or the configured fallback vol, `vol_interpolated` (info) when its
///   vol is interpolated on its own smile
///   ([`Valuation::vol_warnings`](wingspan_pricing::Valuation::vol_warnings)).
///
/// The message of an XSP contract priced through its proxy ends `(via SPXW…)`, the same marker a
/// market warning re-keyed by [`leg_pricing_warnings`] carries.
///
/// A held contract that has **already settled** at the snapshot instant (an
/// SPX AM monthly after 09:30 ET on its expiry day, a PM leg after the close)
/// raises none of those: it is a fixed amount, valued by
/// [`PricedMarket::settlement`]. When that value is an estimate (no
/// post-settlement quote, no final close print) it raises the
/// `expired_leg_unknown_settlement` (warn) an expired leg does, naming what
/// it was valued against. An expired leg's settlement has warnings of its
/// own in the book. Deduplicated, in the order given.
pub fn held_leg_warnings<'a>(
    priced: &PricedMarket,
    contracts: impl IntoIterator<Item = &'a OptionContract>,
) -> Vec<WarningView> {
    let valuation = priced.valuation();
    let mut out: Vec<WarningView> = Vec::new();
    for contract in contracts {
        if !is_live(&valuation, contract) {
            if let Some(view) = settled_today_warning(priced, contract) {
                if !out.contains(&view) {
                    out.push(view);
                }
            }
            continue;
        }
        let mut found = Vec::new();
        if priced.quote_for(contract).is_none() {
            found.push(PricingWarning::MissingQuote {
                contract: contract.to_tos_code(),
            });
        }
        let leg = wingspan_pricing::PositionLeg::new(contract.clone(), 1);
        // Quote presence is decided above, from the snapshot itself.
        found.extend(
            valuation
                .vol_warnings(std::slice::from_ref(&leg))
                .into_iter()
                .filter(|w| !matches!(w, PricingWarning::MissingQuote { .. })),
        );
        for warning in &found {
            let view = if priced.is_proxy_priced(contract) {
                via_proxy(
                    warning,
                    &contract.to_tos_code(),
                    &contract.proxy_contract().to_tos_code(),
                )
            } else {
                pricing_warning(warning)
            };
            if !out.contains(&view) {
                out.push(view);
            }
        }
    }
    out
}

/// The `expired_leg_unknown_settlement` view for a held contract settled at
/// the snapshot instant whose settlement is an estimate; `None` when it is a
/// settlement print (a post-settlement quote, a final PM close).
fn settled_today_warning(priced: &PricedMarket, contract: &OptionContract) -> Option<WarningView> {
    let settled = priced.settlement(contract)?;
    let basis = settled.estimated_against?;
    let code = contract.to_tos_code();
    let at = contract
        .expiry_instant()
        .with_timezone(&chrono_tz::America::New_York)
        .format("%H:%M");
    Some(WarningView {
        severity: Severity::Warn,
        code: "expired_leg_unknown_settlement",
        message: format!(
            "{code} settled at {at} ET today with no settlement price on file; valued at \
             intrinsic against {basis} on every line of the risk graph"
        ),
        trade_id: None,
        contract: Some(code),
    })
}

/// Not yet settled at the valuation's instant — the legs a quote and a vol
/// still matter for.
fn is_live(valuation: &wingspan_pricing::Valuation<'_>, contract: &OptionContract) -> bool {
    valuation.t_at(contract, valuation.now) > 0.0
}

/// `warning` (keyed by the proxy code `quoted`) restated for the proxied
/// contract `own`.
pub(crate) fn via_proxy(warning: &PricingWarning, own: &str, quoted: &str) -> WarningView {
    let mut rekeyed = warning.clone();
    if let Some(contract) = rekeyed.contract_mut() {
        own.clone_into(contract);
    }
    let mut view = pricing_warning(&rekeyed);
    view.message = format!("{} (via {quoted})", view.message);
    view
}

/// The weighted-vega `REF_DTE` [`portfolio_stats`] resolves for the same set,
/// so rows measured against it (via [`trade_dto`]) add up to that total.
#[must_use]
pub fn vega_reference_dte(
    positions: &[Position],
    priced: &PricedMarket,
    params: &wingspan_pricing::PricingParams,
) -> f64 {
    let legs: Vec<wingspan_pricing::PositionLeg> = positions
        .iter()
        .flat_map(|p| p.legs.iter().cloned())
        .collect();
    weighted_vega::resolve_reference(
        &legs,
        priced.valuation().now,
        params.weighted_vega.reference,
    )
    .0
}

/// Aggregate stats for a set of positions.
#[must_use]
pub fn portfolio_stats(
    book: &BookState,
    ids: &[String],
    positions: &[Position],
    priced: &PricedMarket,
    params: &wingspan_pricing::PricingParams,
    today: NaiveDate,
) -> PortfolioStats {
    let marks = priced.marks(today);
    let pnls: Vec<Pnl> = ids
        .iter()
        .filter_map(|id| book.book.get(id))
        .map(|t| t.position.pnl(&marks))
        .collect();
    let total = Pnl::sum(&pnls);
    let legs: Vec<wingspan_pricing::PositionLeg> = positions
        .iter()
        .flat_map(|p| p.legs.iter().cloned())
        .collect();
    let valuation = priced.valuation();
    let provider = priced.provider_greeks.as_ref();
    let (wv, _) =
        displayed::displayed_weighted_vega(&valuation, &legs, &params.weighted_vega, provider);
    let (mut greeks, origins) = priced.market.position_greeks_with(&legs, provider);
    for position in positions.iter().filter(|p| !p.units.is_empty()) {
        greeks += unit_greeks(&position.units);
    }
    PortfolioStats {
        count: positions.len(),
        pnl_open: money(total.open),
        pnl_total: money(total.total),
        greeks,
        weighted_vega: wv.value,
        weighted_vega_reference: wv.reference_label,
        greeks_source: GreeksSourceDto::of_origins(origins),
    }
}

/// Totals for the closed-trades tab.
#[must_use]
pub fn closed_totals(trades: &[TradeDto]) -> ClosedTotals {
    let count = trades.len();
    // `realized` is the pre-fee bank, so that `realized`, `fees` and
    // `pnl_total` add up the way the three columns beneath them do; the net
    // figure is `pnl_total`, never this.
    //
    // Rounded to cents: these are already-rounded money fields summed in
    // binary floating point, where -162.35 + 135.20 lands on -27.15000000000001
    // and the client would have to know to round a *total* it was handed.
    let realized = cents(trades.iter().map(|t| t.realized).sum());
    let fees = cents(trades.iter().map(|t| t.fees).sum());
    let pnl_total = cents(trades.iter().map(|t| t.pnl_total).sum());
    let wins = trades.iter().filter(|t| t.pnl_total > 0.0).count();
    let days: i64 = trades.iter().map(|t| t.dit).sum();
    ClosedTotals {
        realized,
        fees,
        pnl_total,
        count,
        win_rate: if count == 0 {
            0.0
        } else {
            wins as f64 / count as f64
        },
        avg_days_held: if count == 0 {
            0.0
        } else {
            days as f64 / count as f64
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn contracts_go_out_lowercase_with_both_codes() {
        let contract = OptionContract {
            underlying: "SPX".into(),
            root: "SPXW".into(),
            expiry: NaiveDate::from_ymd_opt(2026, 8, 21).unwrap(),
            settlement: Settlement::Pm,
            strike: dec!(5875),
            right: Right::Put,
            multiplier: 100,
        };
        let dto = ContractDto::of(&contract);
        assert_eq!(dto.settlement, "pm");
        assert_eq!(dto.right, "put");
        assert_eq!(dto.strike, 5875.0);
        assert_eq!(dto.tos_code, "SPXW260821P5875");
        assert_eq!(dto.osi, "SPXW  260821P05875000");
        // Money is a number, not the string a bare Decimal would serialize to.
        let json = serde_json::to_value(&dto).unwrap();
        assert!(json["strike"].is_number());
    }

    #[test]
    fn closed_totals_are_zero_rather_than_nan_when_there_is_nothing() {
        let totals = closed_totals(&[]);
        assert_eq!(totals.count, 0);
        assert_eq!(totals.win_rate, 0.0);
        assert_eq!(totals.avg_days_held, 0.0);
    }

    fn snapshot_at(
        as_of: DateTime<Utc>,
        spot_as_of: DateTime<Utc>,
        quote_as_of: &[DateTime<Utc>],
    ) -> MarketSnapshot {
        let contract = OptionContract {
            underlying: "SPX".into(),
            root: "SPXW".into(),
            expiry: NaiveDate::from_ymd_opt(2026, 9, 18).unwrap(),
            settlement: Settlement::Pm,
            strike: dec!(7750),
            right: Right::Put,
            multiplier: 100,
        };
        MarketSnapshot {
            as_of,
            spot_source: "cache".into(),
            option_source: "cache".into(),
            degraded: Vec::new(),
            spot: wingspan_core::market::UnderlyingQuote {
                symbol: "SPX".into(),
                last: dec!(7750),
                change: None,
                as_of: spot_as_of,
            },
            quotes: quote_as_of
                .iter()
                .map(|as_of| wingspan_core::market::OptionQuote {
                    contract: contract.clone(),
                    bid: None,
                    ask: None,
                    last: None,
                    mark: Some(dec!(12.5)),
                    iv_hint: None,
                    greeks_hint: None,
                    as_of: *as_of,
                    volume: None,
                    open_interest: None,
                })
                .collect(),
            forwards: BTreeMap::new(),
            product_spots: Vec::new(),
        }
    }

    fn utc(hour: u32) -> DateTime<Utc> {
        NaiveDate::from_ymd_opt(2026, 8, 31)
            .unwrap()
            .and_hms_opt(hour, 0, 0)
            .unwrap()
            .and_utc()
    }

    #[test]
    fn data_as_of_is_the_oldest_thing_behind_the_snapshot() {
        // The ladder stamps `as_of = now` on every snapshot, cache-sourced
        // ones included, so the pill's age has to come from `data_as_of`.
        let dto = SnapshotDto::of(
            &snapshot_at(utc(14), utc(11), &[utc(12), utc(10)]),
            true,
            false,
        );
        assert_eq!(dto.as_of, utc(14));
        assert_eq!(dto.data_as_of, utc(10));
    }

    #[test]
    fn data_as_of_reports_the_cached_options_when_only_the_spot_is_live() {
        // Live spot over cached options: the honest age is the cached side.
        let dto = SnapshotDto::of(&snapshot_at(utc(14), utc(14), &[utc(9)]), true, false);
        assert_eq!(dto.data_as_of, utc(9));
    }

    #[test]
    fn data_as_of_falls_back_to_the_spot_when_nothing_was_quoted() {
        let dto = SnapshotDto::of(&snapshot_at(utc(14), utc(13), &[]), true, false);
        assert_eq!(dto.data_as_of, utc(13));
    }

    /// The SPA can send a whole `ContractDto` it took off a chain row: the
    /// derived keys are ignored, and the two it may leave out default.
    #[test]
    fn a_model_contract_ignores_derived_keys_and_defaults_the_rest() {
        let full: ModelLegDto = serde_json::from_value(serde_json::json!({
            "contract": {
                "underlying": "SPX", "root": "SPXW", "expiry": "2026-10-16",
                "settlement": "pm", "strike": 7700.0, "right": "call",
                "multiplier": 100, "osi": "SPXW  261016C07700000",
                "tos_code": "SPXW261016C7700"
            },
            "qty": -2
        }))
        .expect("extra keys are not a refusal");
        assert_eq!(full.qty, -2);
        assert_eq!(full.contract.settlement, SettlementDto::Pm);
        assert_eq!(full.contract.right, RightDto::Call);

        let bare: ModelContractDto = serde_json::from_value(serde_json::json!({
            "root": "SPX", "expiry": "2026-10-16", "settlement": "am",
            "strike": 7500, "right": "put"
        }))
        .expect("underlying and multiplier are optional");
        assert_eq!(bare.underlying, None);
        assert_eq!(bare.multiplier, None);

        // A fractional quantity never reaches the service layer.
        assert!(serde_json::from_value::<ModelLegDto>(serde_json::json!({
            "contract": serde_json::to_value(&bare).unwrap(), "qty": 1.5
        }))
        .is_err());
        // Nor does a domain-cased enum.
        assert!(
            serde_json::from_value::<ModelContractDto>(serde_json::json!({
                "root": "SPX", "expiry": "2026-10-16", "settlement": "Am",
                "strike": 7500, "right": "put"
            }))
            .is_err()
        );
    }

    /// A request with no `model_legs` key at all is the request it was
    /// before the field existed.
    #[test]
    fn model_legs_default_to_none_on_every_request_that_carries_them() {
        let graph: RiskGraphRequest = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(graph.model_legs.is_empty());
        let what_if: WhatIfRequest = serde_json::from_value(serde_json::json!({
            "trade_ids": [], "price": 7000.0, "date": "2026-09-18"
        }))
        .unwrap();
        assert!(what_if.model_legs.is_empty());
        let portfolio: PortfolioRequest = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(portfolio, PortfolioRequest::default());
    }

    #[test]
    fn a_model_contract_round_trips_the_contract_it_was_made_from() {
        let contract = OptionContract {
            underlying: "SPX".into(),
            root: "SPX".into(),
            expiry: NaiveDate::from_ymd_opt(2026, 10, 16).unwrap(),
            settlement: Settlement::Am,
            strike: dec!(7412.5),
            right: Right::Put,
            multiplier: 100,
        };
        let dto = ModelContractDto::of(&contract);
        assert_eq!(dto.strike, 7412.5);
        assert_eq!(dto.settlement, SettlementDto::Am);
        assert_eq!(
            serde_json::to_value(&dto).unwrap()["settlement"],
            serde_json::json!("am")
        );
    }

    fn chain_quote(
        strike: Decimal,
        right: Right,
        mark: Option<f64>,
    ) -> (OptionQuote, ContractAnalytics) {
        let contract = OptionContract {
            underlying: "SPX".into(),
            root: "SPX".into(),
            expiry: NaiveDate::from_ymd_opt(2026, 10, 16).unwrap(),
            settlement: Settlement::Am,
            strike,
            right,
            multiplier: 100,
        };
        let quote = wingspan_core::market::OptionQuote {
            contract: contract.clone(),
            bid: Some(dec!(9.5)),
            ask: Some(dec!(10.5)),
            last: None,
            mark: mark.and_then(Decimal::from_f64_retain),
            iv_hint: Some(0.17),
            greeks_hint: None,
            as_of: utc(12),
            volume: Some(12),
            open_interest: None,
        };
        let analytics = ContractAnalytics {
            contract,
            iv: mark.map(|_| 0.16),
            iv_source: None,
            mark,
            greeks: mark.map(|_| Greeks {
                delta: 0.5,
                ..Greeks::default()
            }),
            forward: 7790.0,
            greeks_source: GreekFlags::default(),
        };
        (quote, analytics)
    }

    /// Calls and puts meet on one row per strike, ascending; a strike quoted
    /// on one side only is still a row; and an unsolved contract keeps its
    /// prices but carries no IV or greeks.
    #[test]
    fn chain_rows_pair_the_two_sides_of_each_strike() {
        let (quotes, analytics): (Vec<_>, Vec<_>) = [
            chain_quote(dec!(7700), Right::Call, Some(10.0)),
            chain_quote(dec!(7700), Right::Put, Some(9.0)),
            chain_quote(dec!(7650), Right::Put, None),
            chain_quote(dec!(7712.5), Right::Call, Some(4.0)),
        ]
        .into_iter()
        .unzip();
        let rows = chain_rows(&quotes, &analytics);
        let strikes: Vec<f64> = rows.iter().map(|r| r.strike).collect();
        assert_eq!(strikes, [7650.0, 7700.0, 7712.5]);

        assert!(rows[0].call.is_none());
        let unsolved = rows[0].put.as_ref().unwrap();
        assert_eq!(unsolved.mark, None, "no mark: the SPA shows a dash");
        assert_eq!(unsolved.iv, None);
        assert_eq!(unsolved.greeks, None);
        assert_eq!(unsolved.bid, Some(9.5), "the provider's prices still show");

        let call = rows[1].call.as_ref().unwrap();
        assert_eq!(call.contract.right, "call");
        assert_eq!(call.mark, Some(10.0));
        assert_eq!(call.iv, Some(0.16));
        assert_eq!(call.iv_hint, Some(0.17));
        assert_eq!(call.volume, Some(12));
        assert_eq!(rows[1].put.as_ref().unwrap().contract.right, "put");
        assert!(rows[2].put.is_none());
    }

    #[test]
    fn expiry_kinds_go_out_snake_case() {
        let names: Vec<&str> = [
            ExpiryKind::Daily,
            ExpiryKind::Weekly,
            ExpiryKind::Monthly,
            ExpiryKind::Quarterly,
            ExpiryKind::Eom,
            ExpiryKind::Unknown,
        ]
        .into_iter()
        .map(expiry_kind)
        .collect();
        assert_eq!(
            names,
            ["daily", "weekly", "monthly", "quarterly", "eom", "unknown"]
        );
        // And they agree with the domain enum's own serde, which the
        // marketdata crate documents as the provider-facing spelling.
        for kind in [ExpiryKind::Weekly, ExpiryKind::Eom] {
            assert_eq!(serde_json::to_value(kind).unwrap(), expiry_kind(kind));
        }
    }

    #[test]
    fn a_model_warning_keeps_its_contract_and_grade() {
        let view = pricing_warning(&PricingWarning::MissingQuote {
            contract: "SPX270219P7325".into(),
        });
        assert_eq!(view.code, "missing_quote");
        assert_eq!(view.severity, Severity::Warn);
        assert_eq!(view.contract.as_deref(), Some("SPX270219P7325"));
    }
}
