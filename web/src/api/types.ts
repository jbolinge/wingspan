/**
 * TypeScript mirror of `docs/IPC.md` — the frozen contract this SPA shares
 * with the desktop app's Tauri commands and with `wingspan-devserver`'s
 * `/api/v1`. Change `docs/IPC.md` first; this file follows it field for field.
 *
 * Money fields arrive as JSON numbers (serialized `Decimal`); vols and greeks
 * are floats. Timestamps are RFC 3339 UTC strings unless the field name says
 * "date", in which case it is a naive `YYYY-MM-DD`.
 */

/** RFC 3339 UTC instant, e.g. `2026-08-31T14:30:02Z`. */
export type Instant = string
/** Naive calendar date, `YYYY-MM-DD`. */
export type IsoDate = string

export const SPOT_SOURCES = [
  'thetadata',
  'schwab',
  'tastytrade',
  'yfinance',
  'cache',
  'statement',
  'fixture',
] as const
export type QuoteSource = (typeof SPOT_SOURCES)[number]

/** `[thetadata] greeks` — which greeks the user asked for (additive, 0.8.0). */
export type GreeksMode = 'computed' | 'thetadata'
/** Where one displayed greek came from; `mixed` only on totals. Open set. */
export type GreekOrigin = 'computed' | 'thetadata' | 'mixed' | (string & {})
/** Per-greek origin of a displayed number. Absent on a server that predates
 *  0.8.0, which means every greek is computed. */
export interface GreeksSource {
  delta: GreekOrigin
  gamma: GreekOrigin
  theta: GreekOrigin
  vega: GreekOrigin
}

export interface SpotQuote {
  symbol: string
  last: number
  change: number
  as_of: Instant
}

export interface MarketSnapshot {
  /** When the ladder last ran — a refresh time, never a data age: a snapshot
   *  served wholly from the cache still stamps *now* here. */
  as_of: Instant
  /** Oldest timestamp on the data actually behind the snapshot (the spot and
   *  every quote). This is what the provider pill ages off. */
  data_as_of: Instant
  spot_source: QuoteSource
  option_source: QuoteSource
  degraded: string[]
  spot: SpotQuote | null
  quote_count: number
  market_open: boolean
  /** True while the app is looking at a past instant (time travel): every
   *  number in the snapshot is the provider's history as of `as_of`.
   *  Absent on a server that predates 0.7.0. */
  historical?: boolean
  /** The `[thetadata] greeks` setting (additive since 0.8.0); absent on an
   *  older server = `computed`. */
  greeks_mode?: GreeksMode
  /** Additive since 0.9.0: levels of the proxied products (XSP) when a
   *  provider gave one. */
  product_spots?: SpotQuote[]
}

/* ---------- the active underlying (additive since 0.9.0) ---------- */

export interface BookUnderlying {
  symbol: string
  open_trades: number
  closed_trades: number
}

/** `underlyings` — `GET /api/v1/underlyings`; also what `set_underlying`
 *  answers. */
export interface UnderlyingsResponse {
  /** The active group, e.g. `SPX`. */
  active: string
  /** The active group's products, base first: `["SPX","XSP"]`. */
  products: string[]
  /** The exercise/dividend sentence; null for an index group. */
  note: string | null
  /** SPX first, then alphabetical. */
  underlyings: BookUnderlying[]
  /** Non-SPX groups switched to, newest first. */
  recent: string[]
}

/** `set_underlying` — `PUT /api/v1/underlyings/active`. */
export interface SetUnderlyingRequest {
  symbol: string
}

/** `chain_expirations`' optional argument. */
export interface ChainExpirationsRequest {
  underlying?: string
}

/** The `trades_changed` event's payload (`reason: "underlying"` on a switch). */
export interface TradesChangedEvent {
  reason?: string
}

/**
 * delta/gamma per 1 index point; vega per 1.00 vol point;
 * theta = reprice at T-1 calendar day.
 */
export interface Greeks {
  delta: number
  gamma: number
  theta: number
  vega: number
}

export type Right = 'put' | 'call'
export type Settlement = 'am' | 'pm'

export interface OptionContract {
  underlying: string
  root: string
  expiry: IsoDate
  settlement: Settlement
  strike: number
  right: Right
  multiplier: number
  osi: string
  tos_code: string
}

export interface Leg {
  contract: OptionContract
  qty: number
  /** null for legs contributed by an unmatched order. */
  avg_cost: number | null
  mark: number | null
  bid: number | null
  ask: number | null
  /** Our solved IV, not the provider hint. */
  iv: number | null
  /** Per-contract greeks — NOT multiplied by qty. */
  greeks: Greeks
  dte: number
  quote_as_of: Instant | null
  quote_source: QuoteSource | null
  /** Additive since 0.8.0: which of `greeks` are the provider's. */
  greeks_source?: GreeksSource
  /** Additive since 0.9.0: `SPXW` when an XSP leg was priced from the
   *  proxy; absent on its own quote. */
  priced_from?: 'SPXW'
}

export type WarningSeverity = 'info' | 'warn' | 'error'

export interface Warning {
  severity: WarningSeverity
  code: string
  message: string
  trade_id: string | null
  contract: string | null
}

export interface QuarantinedOrder {
  raw: string
  reason: string
  /** Execution the order collided with, when known. */
  claimed_by: string | null
}

export type TradeStatus = 'open' | 'closed'

export interface Trade {
  id: string
  name: string
  status: TradeStatus
  opened_on: IsoDate
  closed_on: IsoDate | null
  /** Calendar days in trade. */
  dit: number
  /** Days to the front expiry of open legs; null when nothing is open. */
  dte: number | null
  structure: string
  /** |net premium| — debit positive, credit negative per the label. */
  cost: number
  value: number
  pnl_open: number
  pnl_total: number
  /** % of cost basis; null when the basis is zero. */
  pnl_pct: number | null
  realized: number
  fees: number
  greeks: Greeks
  /** Against `TradesResponse.portfolio_all.weighted_vega_reference`, so the
   *  rows add up to `portfolio_all.weighted_vega`. */
  weighted_vega: number
  /** Age in seconds of the worst quote backing the P&L. */
  staleness_secs: number | null
  /** True when an unexpired leg has no quote at all, so `staleness_secs`
   *  speaks for the quoted legs only; always false on a closed trade. */
  staleness_partial: boolean
  warnings: Warning[]
  legs: Leg[]
  /** Additive since 0.10.0: shares / index units held, omitted when none —
   *  read as `trade.units ?? []`. */
  units?: UnitHolding[]
  /** Additive since 0.6.1: held contracts that expired before the valuation
   *  date — no longer in `legs`, valued at their settlement. Close models
   *  their close on a model account (Commit then records it). */
  expired_legs: ExpiredLeg[]
  quarantined: QuarantinedOrder[]
  /** Additive since 0.8.0: origin of `greeks` (and `weighted_vega`'s vega). */
  greeks_source?: GreeksSource
}

/** Shares (stock) or units (index, 1 delta each) a trade holds (0.10.0). */
export interface UnitHolding {
  underlying: string
  /** Signed whole number, never 0. */
  qty: number
  /** Per share or index point. */
  avg_cost: number | null
  mark: number | null
  /** Per unit, in the group's points: delta 1 (XSP 0.1), the rest 0. */
  greeks: Greeks
}

/** A held contract past its expiry that no Closed row records yet. */
export interface ExpiredLeg {
  contract: OptionContract
  qty: number
  /** null for legs contributed by an unmatched order. */
  avg_cost: number | null
  /** Per contract: what the book values it at (the settlement ladder); null
   *  when there is no evidence at all, which the book counts as 0. */
  settlement: number | null
}

export interface PortfolioStats {
  count: number
  pnl_open: number
  pnl_total: number
  greeks: Greeks
  weighted_vega: number
  /** e.g. `30d` (default) or `front_expiry (2026-09-18)` — shown next to the
   *  W.V column. Every `Trade.weighted_vega` in the same response is measured
   *  against `portfolio_all`'s. */
  weighted_vega_reference: string
  /** Additive since 0.8.0: origin of `greeks` (and `weighted_vega`'s vega). */
  greeks_source?: GreeksSource
}

export interface TradesResponse {
  as_of: Instant
  trades: Trade[]
  portfolio_all: PortfolioStats
  warning_count: number
  /** Additive since 0.9.0: the group these trades are on. */
  underlying?: string
}

export interface ClosedTotals {
  /** Σ of each trade's `realized` — pre-fee, like the per-row column. */
  realized: number
  fees: number
  /** Σ of each trade's `pnl_total`, i.e. `realized − fees`. */
  pnl_total: number
  count: number
  win_rate: number
  avg_days_held: number
}

export interface ClosedTradesResponse {
  trades: Trade[]
  totals: ClosedTotals
  /** Additive since 0.9.0: the group these trades are on. */
  underlying?: string
}

export type PriceRange = { min: number; max: number } | { pct: number }

export interface RiskGraphRequest {
  trade_ids: string[]
  price_range: PriceRange | null
  points: number
  /** `null` = server preset; otherwise `today` | `+12d` | `expiry:2027-02-19`. */
  dates: string[] | null
  /** Global vol shift in vol points (0.01 = 1 vol pt). */
  vol_shift: number
  vol_shift_by_expiry: Record<string, number>
  spot_override: number | null
  include_realized: boolean
  /** Modeled legs priced at the current mark and drawn as one synthetic
   *  position (`trade_id: "model"` in `per_trade`). `[]` when the model is
   *  off — never absent, so the query key is the same shape either way. */
  model_legs: ModelLeg[]
  /** Additive since 0.10.0: modeled shares / units; omitted when none. */
  model_units?: ModelUnit[]
}

export type RiskLineKind = 't0' | 'tplus' | 'expiry'

export interface RiskLine {
  date: IsoDate
  kind: RiskLineKind
  /**
   * Stable, unique line identity (`t0`, `t+12`, `expiry`,
   * `expiry:2027-02-19`) — also the `breakevens` key. The date is NOT unique:
   * a 0-DTE position puts the T+0 and expiration lines on the same day.
   */
  key: string
  /** Legend text the server suggests; the UI renders `lineLabel` instead. */
  label: string
  pnl: number[]
}

export interface PerTradeLine {
  trade_id: string
  date: IsoDate
  /** `key` of the aggregate line this curve decomposes. */
  key: string
  pnl: number[]
}

/**
 * T+0 greeks over the shared price axis — one value per `prices[i]`, in
 * dollars (already scaled by qty × multiplier). Entries the engine could not
 * produce arrive as JSON `null`, so every read guards with `Number.isFinite`.
 */
export interface RiskGreeks {
  /** `key` of the line these belong to — always `t0`. */
  key: string
  /** $ per 1 index point. */
  delta: number[]
  /** $ of delta change per 1 index point. */
  gamma: number[]
  /** $ per calendar day (reprice at T+1d, ONE-style). */
  theta: number[]
  /** $ per 1.00 vol point. */
  vega: number[]
  /** $ per 1.00 vol point of the reference expiry. */
  weighted_vega: number[]
  /** e.g. `30d` or `front_expiry (2026-10-16)`. */
  weighted_vega_reference: string
}

export interface SigmaBands {
  one: [number, number]
  two: [number, number]
}

/**
 * The line the response-level readouts — `max_profit_on_range`,
 * `max_loss_on_range`, `pop` and `breakevens[key]` — are read from
 * (additive): the canonical expiration line (`key: "expiry"`, the live front
 * expiry's). `drawn: false` says the readouts describe a line that is not
 * among `lines` — the date list does not draw the front expiration, so the
 * engine measured them on it without drawing it. The
 * header names this line ("at EXP …") so a number is never read against the
 * wrong curve.
 */
export interface RiskTerminal {
  /** The line's key — the `breakevens` entry the header reads. */
  key: string
  date: IsoDate
  kind: RiskLineKind
  /** Whether `lines` has this line. */
  drawn: boolean
  /** Its breakevens on the engine's internal PoP analysis axis — found
   *  whatever range is drawn, so one outside the window is still reported. */
  analysis_breakevens: number[]
}

export interface RiskGraphResponse {
  as_of: Instant
  spot: number
  prices: number[]
  lines: RiskLine[]
  /** `null` when the date list has no T+0 line. */
  t0_greeks: RiskGreeks | null
  per_trade: PerTradeLine[]
  breakevens: Record<string, number[]>
  max_profit_on_range: number
  max_loss_on_range: number
  /** P(profit) on the terminal line, lognormal. `null` when the engine has
   *  nothing to measure it with — no legs, no positive vol, or a terminal
   *  instant already past — rendered as an em dash, never as 0.0%. */
  pop: number | null
  sigma_bands: SigmaBands
  /** Front-expiry ATM IV; `null` with no legs or no vol to read (em dash). */
  front_atm_iv: number | null
  /** The line the readouts above describe (additive; see `RiskTerminal`).
   *  Optional so an older answer still type-checks: without it the SPA falls
   *  back to the `expiry` line, else the last line drawn. */
  terminal?: RiskTerminal | null
  /** The engine's live front expiry (additive): the earliest expiry whose
   *  settlement instant is still ahead, else the earliest of all; `null` only
   *  with no legs. Later than an expiry the legs still hold once that one has
   *  settled today. Optional so an older answer still type-checks. */
  front_expiry?: IsoDate | null
  /** Model-side, keyed to a contract — e.g. `iv_solve_failed`, `missing_quote`. */
  warnings: Warning[]
}

export interface WhatIfRequest {
  trade_ids: string[]
  price: number
  date: IsoDate
  /** Global vol shift, decimal (0.01 = 1 vol pt). The SPA sends the graph's
   *  global shift plus the what-if panel's own slider. */
  vol_shift: number
  /**
   * Per-expiry vol shifts (additive): ISO date → decimal shift, added on top
   * of `vol_shift` for legs on that expiry — exactly
   * `RiskGraphRequest.vol_shift_by_expiry`. Absent or `null` = none. The SPA
   * sends the graph's per-expiry map, so the answer sits on the curves.
   */
  vol_shift_by_expiry?: Record<string, number> | null
  include_realized: boolean
  /** Same meaning as on `RiskGraphRequest`, so the what-if answer and the
   *  curves beside it describe the same position. */
  model_legs: ModelLeg[]
  model_units?: ModelUnit[]
}

export interface WhatIfResponse {
  pnl: number
  greeks: Greeks
}

export type ReconciliationStatus = 'match' | 'qty_mismatch' | 'unassigned' | 'missing'

export interface ReconciliationRow {
  tos_code: string
  statement_qty: number
  trades_qty: number
  status: ReconciliationStatus
}

export interface ReconciliationResponse {
  statement_as_of: IsoDate | null
  rows: ReconciliationRow[]
  note: string
  /** Set on an honestly-empty reconciliation from a Legs sheet/CSV source —
   *  there is no account statement to check against, only the sheet's own
   *  values, so an empty `rows` list is not itself a clean bill of health. */
  source_note: string | null
}

export interface WarningsResponse {
  warnings: Warning[]
}

/** Resolved config with secrets redacted; shape is deliberately open. */
export type ConfigResponse = Record<string, unknown>

/* ---------- Settings (desktop only) ---------- */

/**
 * Every field optional: `settings_update` sends only what changed, so an
 * untouched field survives as a comment/value `toml_edit` leaves alone.
 * There is deliberately **no** `python`/`token_path`/`env_file`/
 * `tastytrade.env_file`/`token_config`/`script`/`state_dir`/`trades.root`
 * field — those are path fields, set only through the Rust-side pickers,
 * never written from JS.
 */
export interface SettingsPatch {
  trades?: {
    /** The clock leg dates and statement rows are read in (was `statement_timezone`). */
    timezone?: string
    /** The sheet's tab name (deployer default; the in-app choice outranks it). */
    tab?: string
    /** 0 = manual Reload only; floor 60 otherwise. */
    poll_secs?: number
    /** Whether the fetched bytes are cached under the state dir. */
    cache?: boolean
  }
  schwab?: {
    token_config_key?: string
    app_key_env?: string
    app_secret_env?: string
    refresh?: boolean
  }
  tastytrade?: {
    enabled?: boolean
    client_id_env?: string
    client_secret_env?: string
    refresh_token_env?: string
    sandbox?: boolean
    delayed?: boolean
    api_version?: string
  }
  yfinance?: { enabled?: boolean }
  /** Additive since 0.8.0. `base_url` is free text the server validates
   *  (http/https, a host, no userinfo/query/fragment) and canonicalises. */
  thetadata?: { enabled?: boolean; base_url?: string; greeks?: GreeksMode }
  market?: {
    spot_sources?: string[]
    option_sources?: string[]
    refresh_secs_open?: number
    refresh_secs_closed?: number
    pause_when_hidden?: boolean
  }
  pricing?: {
    risk_free_rate?: number
    dividend_yield?: number
    weighted_vega_reference?: string
    weighted_vega_exponent?: number
  }
  risk_graph?: { points?: number; range_pct?: number; tplus_preset?: string }
}

/** `settings_read` — the settings form's data source; read-only display paths
 *  live in `paths`, never in `settings` itself. */
export type GreeksTier = 'all' | 'first_order' | 'unavailable'

/** What the app knows of the Theta Terminal without any I/O (additive 0.8.0). */
export interface ThetaDataStatus {
  enabled: boolean
  base_url: string
  /** `null` until the first answer or refusal. */
  reachable: boolean | null
  greeks_tier: GreeksTier | null
  detail: string
  /** `null` in computed mode. */
  greeks_detail: string | null
}

export interface SettingsRead {
  /** Path `wingspan.toml` was read from, or `null` when none exists yet. */
  file: string | null
  settings: SettingsPatch
  paths: {
    /** The active trade source's display label, read-only. */
    source_label: string | null
    token_path: string | null
    /** Schwab's — the name is frozen. */
    env_file: string | null
    python: string | null
    tastytrade_env_file: string | null
  }
  /** Schwab's token file, and only Schwab's. */
  token_status: { present: boolean; world_readable: boolean; detail: string } | null
  /** `null` when tastytrade is disabled or unconfigured; never a credential. */
  tastytrade_status: {
    configured: boolean
    sandbox: boolean
    delayed: boolean
    authorized: boolean
    detail: string
  } | null
  /** `null` when Theta Data is disabled or has no client (additive 0.8.0). */
  thetadata_status?: ThetaDataStatus | null
  /** What `wingspan.toml` alone would use, without ever naming the sheet id. */
  source_status: SourceStatus | null
}

/** `settings_update` response — the file the patch was written to. */
export interface SettingsUpdateResponse {
  file: string
}

export type DiagnosticsGrade = 'ok' | 'warn' | 'fail' | 'note'

export interface DiagnosticsRow {
  grade: DiagnosticsGrade
  section: string
  name: string
  detail: string
}

export interface DiagnosticsResponse {
  rows: DiagnosticsRow[]
}

export interface PythonProbe {
  ok: boolean
  detail: string
}

/**
 * What `pick_python` / `pick_env_file` / `pick_token_file` /
 * `pick_tastytrade_env_file` answer. `null` (rather than this) is a cancel.
 *
 * The path is written to `wingspan.toml` before the application is rebuilt on
 * it, so the two can disagree: `applied: false` means the file holds the new
 * path, this session is still running on the old one, and `detail` says why.
 */
export interface PickedPath {
  path: string
  applied: boolean
  detail: string | null
}

export interface ReloadResponse {
  reloaded: boolean
  trades: number
}

/** RFC 9457 problem document. */
export interface ProblemJson {
  type?: string
  title?: string
  status?: number
  detail?: string
}

/* ---------- Event payloads (Tauri events; SSE in the dev harness) ---------- */

export interface ProviderEvent {
  spot_source: QuoteSource
  option_source: QuoteSource
  degraded: string[]
}

/* ---------- The trade source ---------- */

/**
 * How the active book is fed. `sheet` and `csv` are the two live paths (a
 * shared Google Sheet fetched unauthenticated, or a CSV of the same Legs
 * shape); `config` is a deployer-set default source not yet chosen in-app;
 * `demo` is the bundled fixture book; `empty` is nothing loaded at all.
 *
 * `'manual'` is the reserved (not yet built) hand-entry seam a client must
 * still render rather than drop — `set_trade_source` answers 422 for it today.
 */
export type TradeSourceKind = 'sheet' | 'csv' | 'config' | 'demo' | 'empty' | 'manual'

export interface RecentSource {
  kind: TradeSourceKind
  label: string
  tab: string | null
}

/** `GET`/`PUT`/`DELETE /api/v1/trades/source`. */
export interface TradeSourceResponse {
  kind: TradeSourceKind
  /** Masked for a sheet (never a full spreadsheet id); null when `kind` is `empty`. */
  label: string | null
  /** Non-null only for a sheet (including a `config` one). */
  tab: string | null
  /** The CSV's full path; null for a sheet. This — not `kind` — is what says
   *  whether the book came off a file or off a Google Sheet, because a
   *  deployer-configured source of either sort answers `kind: "config"`. */
  path: string | null
  open_trades: number
  closed_trades: number
  legs: number
  rows_skipped: number
  chosen_at: string | null
  fetched_at: string | null
  stale: boolean
  detail: string | null
  auto_refresh_secs: number | null
  recent: RecentSource[]
  /**
   * The active source as an account (additive since 0.6.0): the same values
   * its row in `accounts` carries. `null` under the demo book or with
   * nothing loaded. A model account still answers `kind: "csv"` above —
   * this is what tells it apart from an imported CSV. Optional so an older
   * answer still type-checks.
   */
  account?: TradeSourceAccount | null
}

export interface ProbeTrades {
  open: number
  closed: number
}

/** `POST /api/v1/trades/source/probe` — validate-only: nothing is persisted,
 *  loaded or fetched into the running book. */
export interface TradeSourceProbe {
  label: string
  tab: string | null
  columns_found: string[]
  /** Non-empty ⇒ the import would be refused. */
  columns_missing: string[]
  /** Expected-but-blank ⇒ imported without cost basis / DIT. */
  columns_absent: string[]
  columns_ignored: string[]
  rows: number
  legs: number
  rows_skipped: number
  trades: ProbeTrades
  warnings: Warning[]
  /** Absent unless there is something worth reading first — the one field of
   *  this response that is omitted rather than `null` (`docs/IPC.md`). A
   *  published sheet link, which cannot select a tab by name, is what
   *  produces one today. */
  note?: string | null
}

/** `POST /trades/source/probe` and `PUT /trades/source` request body's `source` field. */
export type TradeSourceRequest =
  | { kind: 'sheet'; url: string; tab?: string }
  | { kind: 'csv'; path: string }
  | { kind: 'manual' }

/** `pick_csv_file` (desktop only): the native chooser's answer, or `null` on a cancel. */
export interface PickedCsv {
  path: string
}

/* ---------- Accounts (additive since 0.6.0) ---------- */

/**
 * `live`: a Google Sheet source — the real brokerage account, never written.
 * `model`: a Legs CSV Wingspan created and owns under `<state_dir>/accounts/`
 * — the only kind `commit_model` writes. `import`: a picked or configured
 * CSV, read in place, never written.
 */
export type AccountKind = 'live' | 'model' | 'import'

/** A model account's fees: dollars per contract per side. */
export interface AccountFees {
  /** SPX/SPXW; the built-in default is 1.26. */
  fee_per_contract: number
  /** XSP; the built-in default is 1.26, the same as SPX's (0.70 before
   *  0.6.1 — an account created then keeps what it stored). */
  fee_per_contract_xsp: number
  /** Anything else (stocks, NDX, RUT); the built-in default is 0.65.
   *  Additive since 0.9.0. */
  fee_per_contract_other?: number
  /** Dollars per share per side, 0–1 with at most 4 decimals; index units
   *  carry no fee. Default 0. Additive since 0.10.0. */
  fee_per_share?: number
}

/** One row of the account menu — `accounts`. */
export interface Account {
  /** Opaque and stable: a model account's slug (`iron-fly-lab`),
   *  `sheet:<12 hex>` for a live sheet, `csv:<12 hex>` for an import. Never
   *  a spreadsheet id, never a path. */
  id: string
  kind: AccountKind
  /** Model: the display name. Live: the masked sheet label. Import: the
   *  file's basename. */
  name: string
  /** The menu's second line. Model: `accounts/<slug>.csv`. Live: the masked
   *  sheet label. Import: the full path. */
  label: string
  /** The sheet's tab for a live account; null otherwise. */
  tab: string | null
  active: boolean
  /** True exactly for `model` — the only kind Commit is enabled on. */
  writable: boolean
  /** Non-null exactly for `model`. */
  fees: AccountFees | null
  /** Non-null exactly for `model`. */
  created_at: Instant | null
}

/** `accounts` — `GET /api/v1/accounts`. */
export interface AccountsResponse {
  /** Live first, then model (by name), then imports. */
  accounts: Account[]
  /** The active row's id; null under the demo book or with nothing loaded. */
  active_id: string | null
  /** What the New account dialog prefills. */
  default_fees: AccountFees
}

/** `trade_source`'s additive `account` field. */
export interface TradeSourceAccount {
  id: string
  name: string
  kind: AccountKind
  writable: boolean
}

/** `select_account` — `PUT /api/v1/accounts/active`. Answers `TradeSourceResponse`. */
export interface SelectAccountRequest {
  id: string
}

/** `create_account` — `POST /api/v1/accounts`. Only `name` is required. */
export interface CreateAccountRequest {
  /** Display name; Rust derives the slug (and so the file name) from it. */
  name: string
  /** Defaults to `default_fees.fee_per_contract`. 0–100, at most 2 decimals. */
  fee_per_contract?: number
  /** Defaults to `default_fees.fee_per_contract_xsp`. 0–100, at most 2 decimals. */
  fee_per_contract_xsp?: number
  /** Defaults to 0.65. 0–100, at most 2 decimals. */
  fee_per_contract_other?: number
  /** Defaults to 0. 0–1, at most 4 decimals. */
  fee_per_share?: number
  /** Switch to the new account at once; defaults to true. */
  select?: boolean
}

export interface CreateAccountResponse {
  account: Account
  /** What `select_account` answered; null when `select` was false. */
  trade_source: TradeSourceResponse | null
}

/** `update_account` — `PATCH /api/v1/accounts`. Model accounts only; answers
 *  the account's `Account` row. Changes the registry only — fees apply to
 *  later commits. */
export interface UpdateAccountRequest {
  id: string
  name?: string
  fee_per_contract?: number
  fee_per_contract_xsp?: number
  fee_per_contract_other?: number
  fee_per_share?: number
}

/** `delete_account` — `DELETE /api/v1/accounts/{id}`. Model accounts only:
 *  a `live` or `import` id is refused exactly as `update_account` refuses
 *  it. Removes the account's CSV, its `.bak` and its registry entry. */
export interface DeleteAccountRequest {
  id: string
}

export interface DeleteAccountResponse {
  deleted: { id: string; name: string }
  /** `trade_source` after the delete. Deleting the active account is a
   *  Clear: the book falls back to config, the demo book or nothing — never
   *  to another account. */
  trade_source: TradeSourceResponse
}

/* ---------- Commit (additive since 0.6.0) ---------- */

/** One leg to commit: a model leg plus, optionally, the fill price. */
export interface CommitLeg {
  contract: ModelContract
  /** Signed, non-zero, |qty| ≤ 999 — exactly a model leg's. */
  qty: number
  /** Per contract, in the contract's own dollars; ≥ 0, ≤ 100000, at most 4
   *  decimals. Absent or null = the current mark (refused with
   *  `commit-unpriced` when the snapshot does not quote the contract) — or,
   *  for a contract that expired before today, its settlement value. */
  price?: number | null
}

/** Modeled shares / units to commit (0.10.0). */
export interface CommitUnit {
  underlying: string
  /** Signed, non-zero, |qty| ≤ 100000. */
  qty: number
  /** Per share or point, the option rules. Absent or null = the mark. */
  price?: number | null
}

/** `commit_model` — `POST /api/v1/model/commit`. */
export interface CommitModelRequest {
  /** May be `[]` when `units` is not. */
  legs: CommitLeg[]
  units?: CommitUnit[]
  /** Trades the legs may close against and/or add to; `[]` = none. */
  trade_ids: string[]
  /** Non-empty (after trimming) = opening rows go to a new trade of this
   *  name; otherwise to the one trade `trade_ids` names. */
  new_trade_name: string | null
  /** True: plan and answer, write nothing — the dialog's live preview. */
  dry_run: boolean
}

/** `settlement` (since 0.6.1): an expired contract's leg with no price
 *  given, booked at the value the book settles it at. Such a leg may only
 *  close, carries no fee and is dated its expiry. */
export type CommitPriceSource = 'given' | 'mark' | 'settlement'

/** A netted leg with the price it is booked at. */
export interface CommitPricedLeg {
  contract: OptionContract
  qty: number
  price: number
  price_source: CommitPriceSource
}

/** Netted shares / units with the price they are booked at (0.10.0). */
export interface CommitPricedUnit {
  underlying: string
  qty: number
  price: number
  price_source: CommitPriceSource
}

export type CommitAction = 'open' | 'close'

/** One row closed (fully or partly) or added. */
export interface CommitLine {
  action: CommitAction
  trade_id: string
  /** The fill's side: closing a short row is a `buy`. */
  side: OrderSide
  /** Unsigned. */
  qty: number
  tos_code: string
  price: number
  fees: number
  /** The date the row is written with (additive since 0.6.1): the
   *  response's `date`, or the contract's expiry for the close of an expired
   *  one. */
  date: IsoDate
}

/** Where the opening rows go; `new: true` for a trade the commit creates
 *  (its `id` is the one it will have). */
export interface CommitTrade {
  id: string
  name: string
  new: boolean
}

export interface CommitModelResponse {
  /** True only when the account file was written. */
  committed: boolean
  account: { id: string; name: string }
  /** The valuation date written as Opened / Closed. */
  date: IsoDate
  /** Null when nothing opens (a pure close). */
  trade: CommitTrade | null
  legs: CommitPricedLeg[]
  /** Additive since 0.10.0; omitted when none. */
  units?: CommitPricedUnit[]
  /** Unit rows included, `tos_code` holding the bare symbol. */
  lines: CommitLine[]
  rows_closed: number
  rows_split: number
  rows_added: number
  fees: number
  /** Credit positive, debit negative, after fees. */
  net_cash: number
  /** The account's counts after the commit (a dry run: as they would be). */
  trades_open: number
  trades_closed: number
}

/** Part of `settings_read`: what `wingspan.toml` alone would use, without
 *  ever naming the sheet id. */
export interface SourceStatus {
  kind: TradeSourceKind
  configured: boolean
  /** `"docs.google.com"` or `null` — never the spreadsheet id. */
  host: string | null
  tab: string | null
}

/* ---------- The option chain and modeled legs ---------- */

/**
 * How an expiration is listed. An open set — the server may grow a kind, and
 * the strip renders whatever arrives.
 */
export type ExpiryKind = 'daily' | 'weekly' | 'monthly' | 'quarterly' | 'eom' | 'unknown' | (string & {})

/**
 * One listed expiration. Identified by `(expiry, root)`: a third Friday is
 * listed twice, `SPX`/AM and `SPXW`/PM.
 */
export interface ChainExpiry {
  expiry: IsoDate
  /** Calendar days from the valuation date; 0 on expiry day. */
  dte: number
  root: string
  settlement: Settlement
  kind: ExpiryKind
}

/** `chain_expirations` — `GET /api/v1/chain/expirations`. */
export interface ChainExpirationsResponse {
  /** When this list was fetched. */
  as_of: Instant
  /** The provider that answered; `fixture` for the demo. */
  source: string
  underlying: string
  /** True when served from the in-memory cache after a failed refetch. */
  stale: boolean
  /** Every provider skipped or failed, one sentence each. */
  degraded: string[]
  /** Sorted by expiry, then root (`SPX` before `SPXW`); unexpired only. */
  expirations: ChainExpiry[]
}

/** How much of an expiration an `option_chain` request wants. `near`: a
 *  per-symbol provider (tastytrade) stops at the window around spot, 70–120 %
 *  of it; `all`: every strike it lists — what the All strikes button sends,
 *  so a 3000 put on a six-month expiry gets its row. A whole-expiry
 *  provider answers both with everything. */
export type ChainScope = 'near' | 'all'

/** The product a chain is on: `SPX`, `XSP`, `ACME`… */
export type ChainUnderlying = string

/** `option_chain` — `POST /api/v1/chain`. */
export interface OptionChainRequest {
  expiry: IsoDate
  root: string
  /** Defaults to `near` when omitted (additive since 0.4.7). */
  scope?: ChainScope
  /**
   * The chain's underlying (additive since 0.5.0): `XSP` asks for the SPX
   * chain of `(expiry, root)` as Mini-SPX — strikes, spot and prices ÷ 10,
   * root `XSP`, PM-settled, greeks in the XSP option's own terms. Absent =
   * the configured underlying (SPX).
   */
  underlying?: ChainUnderlying
}

/** One side of one strike. `mark: null` means unpriceable — shown as "—" and
 *  never modeled. */
export interface ChainQuote {
  contract: OptionContract
  bid: number | null
  ask: number | null
  mark: number | null
  last: number | null
  /** OUR solved IV (the chain, the table and the graph agree); null when the
   *  solve failed. */
  iv: number | null
  /** The provider's own IV — diagnostics only, never displayed as ours. */
  iv_hint: number | null
  /**
   * OUR per-contract greeks (qty 1); null whenever `iv` is. In the **chain
   * underlying's own points**: on an SPX chain the units of `Leg.greeks`; on
   * an XSP chain the XSP option's own (delta as SPX's, gamma × 10, theta and
   * vega ÷ 10, relative to the SPXW proxy). Position, ticket and risk-graph
   * greeks are SPX-point exposure instead, where an XSP leg counts one tenth
   * of the proxy's.
   */
  greeks: Greeks | null
  volume: number | null
  open_interest: number | null
  /** When the provider quoted this contract — always present. */
  quote_as_of: Instant
  /** Additive since 0.8.0: which of `greeks` are the provider's; `null` iff
   *  `greeks` is. */
  greeks_source?: GreeksSource | null
}

export interface ChainRow {
  strike: number
  call: ChainQuote | null
  put: ChainQuote | null
}

export interface OptionChainResponse {
  as_of: Instant
  source: string
  stale: boolean
  degraded: string[]
  underlying: string
  /** The current snapshot's spot — the chain never has its own. */
  spot: number
  expiry: IsoDate
  root: string
  settlement: Settlement
  dte: number
  /** The forward the IVs were solved against. */
  forward: number
  /** Strike ascending; every listed strike, even with only one side quoted. */
  rows: ChainRow[]
  /** Model-side only (`iv_solve_failed`, `iv_clamped`), keyed to a contract. */
  warnings: Warning[]
  /** Additive since 0.9.0: `SPXW` when an XSP chain was built from the
   *  proxy; absent on its own quotes. */
  priced_from?: 'SPXW'
  /** Additive since 0.8.0: origin of the greeks across the whole chain. */
  greeks_source?: GreeksSource
}

/**
 * A contract as the model sends it: the frozen `OptionContract` minus the
 * derived `osi`/`tos_code` (which the server ignores rather than refuses, so
 * a full `OptionContract` is accepted too).
 */
export interface ModelContract {
  underlying: string
  root: string
  expiry: IsoDate
  settlement: Settlement
  strike: number
  right: Right
  multiplier: number
}

/** A modeled leg on the wire: a non-zero integer quantity, |qty| ≤ 999. */
export interface ModelLeg {
  contract: ModelContract
  qty: number
}

/** `set_model_contracts` — `PUT /api/v1/model/contracts`. The complete set;
 *  an empty list clears the extra quote universe. */
export interface SetModelContractsRequest {
  contracts: ModelContract[]
}

export interface SetModelContractsResponse {
  contracts: number
  quoted: number
  /** TOS codes of the registered contracts the refreshed snapshot has no
   *  quote for — those are priced from neighbouring strikes. */
  missing: string[]
  refreshed: boolean
  /** One sentence when the refresh failed or timed out (the extras are still
   *  registered). */
  detail: string | null
}

/** `portfolio` — the Tauri command's request, and `POST /api/v1/portfolio`'s
 *  body. Empty `ids` with no model is the empty set here (the whole book for
 *  `risk_graph`/`what_if`); `{ ids: [], model_legs }` is the model alone, as
 *  in all three model-aware commands. */
export interface PortfolioRequest {
  ids: string[]
  model_legs: ModelLeg[]
  model_units?: ModelUnit[]
}

/** Modeled shares / index units on the wire (0.10.0): `underlying` is a
 *  product of the active group, `qty` a non-zero integer, |qty| ≤ 100000. */
export interface ModelUnit {
  underlying: string
  qty: number
}

/** `underlying_stats` — `GET /api/v1/underlying/stats` (0.10.0). */
export interface UnderlyingStatsRequest {
  /** Absent = the active group's base. */
  underlying?: string
}

export interface UnderlyingStats {
  underlying: string
  as_of: Instant
  /** The day range and its `session` are null together. */
  open: number | null
  high: number | null
  low: number | null
  session: IsoDate | null
  /** At-the-money implied volatility at `iv_days` days; a fraction. */
  iv: number | null
  iv_days: number
  /** The expirations `iv` was interpolated from (one when flat). */
  iv_expiries: IsoDate[]
  iv_source: string | null
}

/** The spread a thinkorswim order line is written as — `Strategy` in
 *  `wingspan-core`, snake_case. The formatter only ever emits the 1:1 named
 *  spreads and `single`; `ratio_butterfly`/`back_ratio` are the parser's and
 *  listed so the union matches the enum. */
export type TosStrategy =
  | 'single'
  | 'vertical'
  | 'calendar'
  | 'diagonal'
  | 'butterfly'
  | 'ratio_butterfly'
  | 'back_ratio'
  | 'straddle'
  | 'strangle'
  | 'condor'
  | 'iron_condor'

export type OrderSide = 'buy' | 'sell'

/** One leg of a TOS order: the whole order's signed quantity (side flipped
 *  in, order qty multiplied in) — what TOS itself would parse back out. */
export interface TosOrderLeg {
  contract: OptionContract
  qty: number
}

/** One order the modeled legs break into, as a line pasted into TOS. */
export interface TosOrderDto {
  strategy: TosStrategy
  side: OrderSide
  /** Order quantity, > 0; the line writes it `+n`/`-n` by side. */
  qty: number
  /** `SELL -2 IRON CONDOR SPX 100 20 NOV 26 [AM] 8400/8500/7000/6900 CALL/PUT @22.20 LMT` */
  line: string
  /** The per-unit limit written after `@`, side-relative (a credit sold and
   *  a debit bought both read positive); null when the line has no `@… LMT`. */
  net_price: number | null
  legs: TosOrderLeg[]
  /** TOS codes of legs whose value is modeled off a neighbour's vol rather
   *  than quoted; usually empty. */
  unquoted: string[]
}

/** `model_orders` — `POST /api/v1/model/orders`. Validated like the model
 *  legs of `portfolio`: the same limits, the same refusals. */
export interface ModelOrdersRequest {
  model_legs: ModelLeg[]
  model_units?: ModelUnit[]
}

/** A stock order line for modeled shares (0.10.0). */
export interface StockOrderDto {
  side: OrderSide
  /** Unsigned, > 0. */
  qty: number
  symbol: string
  price: number | null
  /** `BUY +100 AAPL @343.50 LMT` */
  line: string
}

export interface ModelOrdersResponse {
  orders: TosOrderDto[]
  /** Additive since 0.10.0; omitted when none. */
  stock_orders?: StockOrderDto[]
  /** Why something modeled has no order line (index units); omitted when
   *  none. Never part of `text`. */
  notes?: string[]
  /** Every `line` (options, then stock), each newline-terminated — what
   *  "Copy all" copies; `''` when there are no orders. */
  text: string
}

/** `copy_text` (desktop only) — one string onto the system clipboard. */
export interface CopyTextRequest {
  text: string
}

/* ---------- Time travel (0.7.0) ---------- */

/** One of the six step buttons: day, hour or quarter-hour, either way. */
export type TimeStep = '-1d' | '-1h' | '-15m' | '+15m' | '+1h' | '+1d'

/**
 * `set_time_travel` — `PUT /api/v1/time`. Exactly one shape per request:
 * back to live, an instant, a step from the current app time, or a New York
 * date (with an optional `HH:MM` New York wall-clock time).
 */
export type TimeTravelRequest =
  | { live: true }
  | { at: Instant }
  | { step: TimeStep }
  | { date: IsoDate; time?: string }

/** Where each step button would land; `null` = that button is disabled. */
export interface TimeSteps {
  minus_1d: Instant | null
  minus_1h: Instant | null
  minus_15m: Instant | null
  plus_15m: Instant | null
  plus_1h: Instant | null
  plus_1d: Instant | null
}

/** `time_travel` / `set_time_travel` — the app's clock and what it may do. */
export interface TimeTravel {
  /** A history provider is configured. False = the app is live-only. */
  available: boolean
  /** One sentence saying why not, when `available` is false. */
  reason: string | null
  /** The history provider's name(s). */
  provider: string | null
  live: boolean
  /** The app's now: the selected instant while travelling, else the present. */
  at: Instant
  /** The real present (the server's base clock). */
  present: Instant
  /** New York date of `at`. */
  date: IsoDate
  /** First date the provider can serve. */
  earliest: IsoDate | null
  /** Regular session of `date`; null when it is not a trading day. */
  session: { open: Instant; close: Instant } | null
  steps: TimeSteps
  timezone: string
}
