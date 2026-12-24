/**
 * Typed mock of the frozen `/api/v1` contract.
 *
 * Activated by `VITE_MOCK=1`, or automatically in dev when the API cannot be
 * reached (see `client.ts`), so every screen is demo-able and testable when no
 * dev API server is running.
 *
 * The data is *derived*, not hand-written: a small BSM surface prices the same
 * leg list into leg marks, position greeks, the risk-graph curves and the
 * what-if answer. That keeps the documented invariant true in mock mode —
 * the `t0` line evaluated at spot equals the dashboard `pnl_total` — so the UI
 * is exercised against numbers that behave like the server's.
 *
 * The book mirrors the wholly synthetic demo book in `fixtures/demo` (the short
 * October strangle, the November iron condor and the closed September put
 * spread the demo book shows) plus a few invented degraded trades —
 * a stale-quote butterfly, a cross-trade-netted calendar and a quarantined
 * closed hedge — so the warnings, quarantine and reconciliation surfaces stay
 * exercised. Every number here is made up; nothing is derived from, or
 * resembles, any real account, and no account identifiers exist here.
 *
 * The option chain (`/chain/expirations`, `/chain`) is priced off the *same*
 * surface as the book, so a held contract shows the same mark, bid and ask on
 * the Model tab as in the positions table — as the server's fixture chain
 * does. Modeled legs (`model_legs`) join the risk graph, the what-if and the
 * portfolio stats as one synthetic position entered at today's mark, so their
 * T+0 contribution at spot is exactly zero, exactly as the server prices them.
 *
 * One underlying group is active at a time (`set_underlying`): `SPX` (SPX and
 * XSP, each on its own listing) or `ACME`, an invented stock with one trade.
 * Views answer for the active group; reconciliation, warnings, the source
 * counts and Commit are whole-book. Test seams: `setMockXspOwnQuotes(false)`
 * prices XSP from SPXW ÷ 10 and says so, `setMockDelayedStock(true)` marks the
 * stock price delayed, `resetMockUnderlying()` goes back to SPX.
 */

import { bsmGreeks, bsmPrice, intrinsic, normCdf, ZERO_GREEKS } from '../lib/bsm'
import { ALL_COMPUTED } from '../lib/greeksSource'
import { addDays, daysBetween, formatExpiry, newYorkDateOf, yearFraction } from '../lib/dates'
import { BUILTIN_FEES } from '../lib/accountFees'
import { DROPPED_DATE_WARNING } from '../lib/lines'
import { groupOf, isIndexSymbol, normalizeSymbol, productsOf, unitNoun, unitRatio } from '../lib/symbols'
import type {
  GreeksMode,
  GreeksSource,
  QuoteSource,
  TimeTravel,
  Account,
  AccountFees,
  AccountsResponse,
  CommitLine,
  CommitModelRequest,
  CommitModelResponse,
  CommitPriceSource,
  CommitTrade,
  CreateAccountResponse,
  DeleteAccountResponse,
  TradeSourceAccount,
  ChainExpirationsResponse,
  ChainExpiry,
  ChainQuote,
  ClosedTradesResponse,
  ConfigResponse,
  Greeks,
  IsoDate,
  Leg,
  MarketSnapshot,
  CommitPricedUnit,
  ModelUnit,
  StockOrderDto,
  UnderlyingStats,
  UnitHolding,
  ModelContract,
  ModelLeg as ModelLegDto,
  ModelOrdersRequest,
  ModelOrdersResponse,
  OptionChainRequest,
  OptionChainResponse,
  OptionContract,
  PortfolioRequest,
  PortfolioStats,
  ProblemJson,
  QuarantinedOrder,
  ReconciliationResponse,
  ReconciliationRow,
  ReloadResponse,
  RecentSource,
  Right,
  RiskGraphRequest,
  RiskGraphResponse,
  RiskGreeks,
  RiskLine,
  RiskLineKind,
  RiskTerminal,
  SetModelContractsRequest,
  SetModelContractsResponse,
  Settlement,
  TosOrderDto,
  Trade,
  TradeSourceProbe,
  TradeSourceRequest,
  TradeSourceResponse,
  TradesResponse,
  Warning,
  WarningsResponse,
  WhatIfRequest,
  WhatIfResponse,
  SpotQuote,
  UnderlyingsResponse,
} from './types'

/* ------------------------------------------------------------------ *
 * Greeks mode (0.8.0): a test seam
 *
 * Default `computed` is the demo and every screenshot: all additive fields
 * are present and read "all computed". `setMockGreeksMode('thetadata')`
 * imitates a Theta Data book: quotes come from `thetadata`, and delta, theta
 * and vega are the provider's while gamma is computed (Options Standard).
 * ------------------------------------------------------------------ */

let mockGreeksMode: GreeksMode = 'computed'

export function setMockGreeksMode(mode: GreeksMode): void {
  mockGreeksMode = mode
}

export function getMockGreeksMode(): GreeksMode {
  return mockGreeksMode
}

function quoteSourceName(): QuoteSource {
  return mockGreeksMode === 'thetadata' ? 'thetadata' : 'yfinance'
}

/** What a leg or chain side reports when it has greeks to report. */
function greeksSourceNow(): GreeksSource {
  return mockGreeksMode === 'thetadata'
    ? { delta: 'thetadata', gamma: 'computed', theta: 'thetadata', vega: 'thetadata' }
    : { ...ALL_COMPUTED }
}


const MULT = 100
const RATE = 0.042
const DIV = 0.013
const WV_EXPONENT = 0.5
/** The server's default weighted-vega reference: a fixed 30 days. */
const WV_REFERENCE = '30d'
const WV_REFERENCE_DAYS = 30

const MOCK_STATE_DIR = '/home/trader/.local/share/com.jbolinge.wingspan/state'
const MOCK_TOKEN_PATH = '/home/trader/.config/wingspan/schwab_token.json'

/**
 * A masked sheet label, matching the shape `label` always takes: never a
 * full spreadsheet id, only its first-and-last few characters either side
 * of an ellipsis. Placeholder id and gid only — never a real one.
 */
const MOCK_SHEET_LABEL = 'docs.google.com/…/1AbCdE…abcd · Legs'
/** A plausible CSV pick — also the example `mock.test.ts` commits against. */
export const MOCK_CSV_PATH = '/home/trader/Downloads/legs.csv'

/** Mutable so the simulated SSE feed can walk the tape. */
let spot = 7750
let spotChange = -12.5
const BASE_SPOT = spot

/* ------------------------------------------------------------------ *
 * Volatility surface
 * ------------------------------------------------------------------ */

/** Rich near-dated, decaying to a long-dated floor — the demo book's term. */
const ATM_LONG = 0.13
const ATM_SPREAD = 0.055
const TERM_TAU = 0.6

/** Raw-SVI wing shape, put-skewed (`rho < 0`), as in the demo surface. */
const SVI_B = 0.6
const SVI_RHO = -0.5
const SVI_SIGMA = 1.5

/** ATM term structure: `0.185` short-dated decaying to `0.130`. */
function atmVol(t: number): number {
  return ATM_LONG + ATM_SPREAD * Math.exp(-Math.max(t, 0) / TERM_TAU)
}

/**
 * A replica of the server's fixture surface (`wingspan-marketdata`'s
 * `FixtureSource`, which prices `fixtures/demo`): raw SVI in standardised
 * moneyness around the forward, so the demo trades priced here land in the
 * same ballpark as the ones `serve --demo` reports.
 */
export function surfaceIv(strike: number, underlying: number, t: number): number {
  const tt = Math.max(t, 1 / 2920)
  const v = atmVol(tt)
  const forward = underlying * Math.exp((RATE - DIV) * tt)
  const k = Math.log(strike / forward)
  const c = -k / (v * Math.sqrt(tt))
  const factor = 1 + SVI_B * (-SVI_RHO * c + Math.sqrt(c * c + SVI_SIGMA * SVI_SIGMA) - SVI_SIGMA)
  return Math.min(1.5, Math.max(0.07, v * Math.sqrt(Math.max(factor, 0))))
}

/* ------------------------------------------------------------------ *
 * Contract helpers
 * ------------------------------------------------------------------ */

/* ------------------------------------------------------------------ *
 * Symbols: the active group, spots and surfaces
 * ------------------------------------------------------------------ */

/** XSP (Mini-SPX) is one tenth of SPX. It is priced on the SPX axis from its
 *  own surface, a little above SPX's (`XSP_VOL_OFFSET`). */
const XSP_DIVISOR = 10
const XSP_VOL_OFFSET = 0.004

/** The invented stock, as `FixtureConfig::acme()`. */
const ACME_SPOT = 187.5
const ACME_CHANGE = 1.85
const ACME_DIV = 0.002
/** XSP's own level at the session's open: not quite SPX ÷ 10, as a second
 *  print never is. */
const XSP_LEVEL = 775.03
const XSP_CHANGE = -1.25

/** The groups this mock has prices for. */
const MOCK_GROUPS: readonly string[] = ['SPX', 'ACME']
const MAX_RECENT_UNDERLYINGS = 10

let mockGroup = 'SPX'
const mockRecentUnderlyings: string[] = []
let mockXspOwn = true
let mockDelayedStock = false

export function setMockXspOwnQuotes(own: boolean): void {
  mockXspOwn = own
}

export function setMockDelayedStock(delayed: boolean): void {
  mockDelayedStock = delayed
}

export function resetMockUnderlying(): void {
  mockGroup = 'SPX'
  mockRecentUnderlyings.length = 0
  mockXspOwn = true
  mockDelayedStock = false
}

/** The spot of a group's price axis. */
function axisSpot(group: string): number {
  return group === 'ACME' ? ACME_SPOT : spot
}

/** The level a product's chain and status show. */
function productSpot(product: string): number {
  if (product === 'XSP') {
    return mockXspOwn ? round2(XSP_LEVEL + (spot - BASE_SPOT) / XSP_DIVISOR) : spot / XSP_DIVISOR
  }
  return round2(axisSpot(product))
}

function divYieldOf(c: { underlying?: string }): number {
  return c.underlying === 'ACME' ? ACME_DIV : DIV
}

/** Whether a leg is priced on XSP's own quote (else SPXW ÷ 10). */
function isOwnXsp(c: { underlying?: string }): boolean {
  return c.underlying === 'XSP' && mockXspOwn
}

/**
 * The contract an option is priced as on its group's price axis, and the
 * factor its *values* are scaled by: an XSP strike 650 is the SPX strike 6500
 * with every price (and, in SPX-point exposure, every greek) times 0.1.
 * Everything else is itself. The Rust twin is `OptionContract::pricing_proxy`.
 */
function proxyOf(c: { underlying?: string; strike: number }): { strike: number; scale: number } {
  return c.underlying === 'XSP'
    ? { strike: c.strike * XSP_DIVISOR, scale: 1 / XSP_DIVISOR }
    : { strike: c.strike, scale: 1 }
}

/** ACME's surface: higher and steeper than the index's (`acme()`). */
function acmeIv(strike: number, t: number): number {
  const tt = Math.max(t, 1 / 2920)
  const v = 0.34 + 0.08 * Math.exp(-tt / TERM_TAU)
  const forward = ACME_SPOT * Math.exp((RATE - ACME_DIV) * tt)
  const c = -Math.log(strike / forward) / (v * Math.sqrt(tt))
  const rho = -0.35
  const factor =
    1 + SVI_B * 0.5 * (-rho * c + Math.sqrt(c * c + SVI_SIGMA * SVI_SIGMA) - SVI_SIGMA)
  return Math.min(2, Math.max(0.1, v * Math.sqrt(Math.max(factor, 0))))
}

/** The implied vol a leg is priced at. */
function legIv(c: { underlying?: string; strike: number }, t: number): number {
  if (c.underlying === 'ACME') return acmeIv(c.strike, t)
  return surfaceIv(proxyOf(c).strike, BASE_SPOT, t) + (isOwnXsp(c) ? XSP_VOL_OFFSET : 0)
}

function osiSymbol(root: string, expiry: IsoDate, right: Right, strike: number): string {
  const yymmdd = expiry.slice(2).replaceAll('-', '')
  const thousandths = String(Math.round(strike * 1000)).padStart(8, '0')
  return `${root.padEnd(6, ' ')}${yymmdd}${right === 'call' ? 'C' : 'P'}${thousandths}`
}

function tosCode(root: string, expiry: IsoDate, right: Right, strike: number): string {
  const yymmdd = expiry.slice(2).replaceAll('-', '')
  return `${root}${yymmdd}${right === 'call' ? 'C' : 'P'}${strike}`
}

function contract(
  expiry: IsoDate,
  strike: number,
  right: Right,
  root = 'SPX',
  settlement: Settlement = 'am',
  underlying = 'SPX',
): OptionContract {
  return {
    underlying,
    root,
    expiry,
    settlement,
    strike,
    right,
    multiplier: MULT,
    osi: osiSymbol(root, expiry, right, strike),
    tos_code: tosCode(root, expiry, right, strike),
  }
}

/* ------------------------------------------------------------------ *
 * Trade specifications
 * ------------------------------------------------------------------ */

interface LegSpec {
  expiry: IsoDate
  strike: number
  right: Right
  qty: number
  root?: string
  settlement?: Settlement
  /** `XSP` for a Mini-SPX leg (its `strike` is the XSP strike), `ACME` for
   *  the stock's; absent = SPX. */
  underlying?: string
  /** Overrides the modelled entry price where the demo book pins a fill. */
  avgCost?: number
}

interface TradeSpec {
  id: string
  name: string
  status: 'open' | 'closed'
  opened_on: IsoDate
  closed_on?: IsoDate
  structure: string
  /** Index level on the open date — drives the modelled cost basis. */
  spotAtOpen: number
  /** Shares / units held; absent on the demo book (see `setMockTradeUnits`). */
  units?: UnitSpec[]
  legs: LegSpec[]
  realized: number
  fees: number
  /** Age of the worst quote behind this row, seconds. */
  staleness: number
  warnings?: Warning[]
  quarantined?: QuarantinedOrder[]
}

const OCT = '2026-10-16'
const NOV = '2026-11-20'
const DEC = '2026-12-18'
const JAN = '2027-01-15'

function quarantinedOrder(raw: string, claimedBy: string): QuarantinedOrder {
  return {
    raw,
    reason: 'duplicate execution claim',
    claimed_by: claimedBy,
  }
}

const TRADE_SPECS: TradeSpec[] = [
  // --- the demo book (`fixtures/demo`, mirrored fill for fill) ---------
  {
    id: 'oct-strangle-2026-08-24',
    name: 'Oct Strangle',
    status: 'open',
    opened_on: '2026-08-24',
    structure: '-1x STRG 8200/7200 OCT26',
    spotAtOpen: 7760,
    staleness: 14,
    legs: [
      { expiry: OCT, strike: 8200, right: 'call', qty: -1, avgCost: 56.45 },
      { expiry: OCT, strike: 7200, right: 'put', qty: -1, avgCost: 57.75 },
    ],
    realized: 0,
    fees: 2.52,
  },
  {
    id: 'nov-condor-2026-08-26',
    name: 'Nov Condor',
    status: 'open',
    opened_on: '2026-08-26',
    structure: '-2x IC 8400/8500/7000/6900 NOV26',
    spotAtOpen: 7742,
    staleness: 14,
    legs: [
      { expiry: NOV, strike: 8400, right: 'call', qty: -2, avgCost: 52.1 },
      { expiry: NOV, strike: 8500, right: 'call', qty: 2, avgCost: 39.0 },
      { expiry: NOV, strike: 7000, right: 'put', qty: -2, avgCost: 62.35 },
      { expiry: NOV, strike: 6900, right: 'put', qty: 2, avgCost: 53.25 },
    ],
    realized: 0,
    fees: 10.08,
  },
  {
    id: 'sep-put-spread-2026-08-10',
    name: 'Sep Put Spread',
    status: 'closed',
    opened_on: '2026-08-10',
    closed_on: '2026-08-21',
    structure: '-2x VERT 7400/7350P SEP26 (closed)',
    spotAtOpen: 7690,
    staleness: 14,
    legs: [],
    // Sold at 9.00, bought back at 6.80, two lots: +440 less 10.08 of fees.
    realized: 440,
    fees: 10.08,
  },
  // --- invented degraded trades: warnings, quarantine, reconciliation ---
  {
    id: 'dec-fly-2026-08-29',
    name: 'Dec Fly',
    status: 'open',
    opened_on: '2026-08-29',
    structure: '2x BF 7700/7500/7300 PUT DEC26 (rolled from SEP26 7500)',
    spotAtOpen: 7748,
    // The stale row: worst quote behind it is 21 minutes old.
    staleness: 1_260,
    legs: [
      { expiry: DEC, strike: 7700, right: 'put', qty: 2 },
      { expiry: DEC, strike: 7500, right: 'put', qty: -4 },
      { expiry: DEC, strike: 7300, right: 'put', qty: 2 },
    ],
    realized: 262,
    fees: 12.6,
    warnings: [
      {
        severity: 'warn',
        code: 'date_outside_window',
        message:
          'File name date 2026-08-29 is a Saturday; the matched fills are dated 2026-08-28. Opened-on (and therefore DIT) uses the file name, per your designation.',
        trade_id: 'dec-fly-2026-08-29',
        contract: null,
      },
      {
        severity: 'info',
        code: 'order_rolled',
        message:
          'The 18 SEP 26 7500 PUT body opened 2026-08-28 at 21.40 and closed 2026-08-31 at 18.75 inside this trade; realised P&L is carried on the trade, not the leg.',
        trade_id: 'dec-fly-2026-08-29',
        contract: 'SPX260918P7500',
      },
    ],
  },
  {
    id: 'jan-calendar-2026-08-20',
    name: 'Jan Calendar',
    status: 'open',
    opened_on: '2026-08-20',
    structure: '2x CAL 7400 PUT JAN27/DEC26',
    spotAtOpen: 7730,
    staleness: 14,
    legs: [
      { expiry: JAN, strike: 7400, right: 'put', qty: 2 },
      { expiry: DEC, strike: 7400, right: 'put', qty: -2 },
    ],
    realized: 0,
    fees: 5.04,
    warnings: [
      {
        severity: 'info',
        code: 'cross_trade_netting',
        message:
          'The account netted this contract across trades: Aug Hedge sold 1x 15 JAN 27 7400 PUT TO CLOSE on 2026-08-27 against this long. Per-trade attribution intentionally differs from broker/tax lots.',
        trade_id: 'jan-calendar-2026-08-20',
        contract: 'SPX270115P7400',
      },
    ],
  },
  // An XSP (Mini-SPX) hedge: ten contracts of the 650 put, one tenth of an SPX
  // 6500 put each — mirrors the Rust demo book's "XSP Hedge".
  {
    id: 'xsp-hedge-2026-08-26',
    name: 'XSP Hedge',
    status: 'open',
    opened_on: '2026-08-26',
    structure: '10x XSP 650P DEC26',
    spotAtOpen: 7740,
    staleness: 14,
    legs: [
      { expiry: DEC, strike: 650, right: 'put', qty: 10, root: 'XSP', settlement: 'pm', underlying: 'XSP', avgCost: 3.8 },
    ],
    realized: 0,
    fees: 12.6,
  },
  // The one stock trade, as the Rust demo book's "ACME Put Spread".
  {
    id: 'acme-put-spread-2026-08-25',
    name: 'ACME Put Spread',
    status: 'open',
    opened_on: '2026-08-25',
    structure: '-5x ACME VERT 175/165P OCT26',
    spotAtOpen: 186,
    staleness: 14,
    legs: [
      { expiry: OCT, strike: 175, right: 'put', qty: -5, root: 'ACME', settlement: 'pm', underlying: 'ACME', avgCost: 4.35 },
      { expiry: OCT, strike: 165, right: 'put', qty: 5, root: 'ACME', settlement: 'pm', underlying: 'ACME', avgCost: 2.05 },
    ],
    realized: 0,
    fees: 6.5,
  },
  {
    id: 'aug-hedge-2026-07-30',
    name: 'Aug Hedge',
    status: 'closed',
    opened_on: '2026-07-30',
    closed_on: '2026-08-27',
    structure: '4x SPXW 7050 PUT SEP26 (weekly round trip)',
    spotAtOpen: 7640,
    staleness: 14,
    legs: [],
    realized: -285,
    fees: 5.04,
    warnings: [
      {
        severity: 'error',
        code: 'duplicate_execution_claim',
        message:
          '6 orders in this file are byte-identical to orders already matched by Oct Strangle, Nov Condor, Dec Fly and Jan Calendar. The statements show the account never held the extra contracts (18 DEC 26 7500 PUT is -4, not -8), so they are quarantined: excluded from legs, cash flow and reconciliation.',
        trade_id: 'aug-hedge-2026-07-30',
        contract: 'SPX261218P7500',
      },
      {
        severity: 'info',
        code: 'settlement_inferred',
        message:
          'SPXW260918P7050 expires on a third Friday but the OPRA root says SPXW/PM. Settlement came from the OPRA code, never from the calendar.',
        trade_id: 'aug-hedge-2026-07-30',
        contract: 'SPXW260918P7050',
      },
    ],
    quarantined: [
      quarantinedOrder(
        'BUY +2 BUTTERFLY SPX 100 18 DEC 26 [AM] 7700/7500/7300 PUT @18.65 LMT FIXED',
        'Dec Fly (exec 2026-08-28 10:41:12, ref 9500000000021)',
      ),
      quarantinedOrder(
        'BUY +2 CALENDAR SPX 100 15 JAN 27 [AM]/18 DEC 26 [AM] 7400 PUT @21.30 LMT FIXED',
        'Jan Calendar (exec 2026-08-20 09:57:44)',
      ),
      quarantinedOrder(
        'SELL -2 IRON CONDOR SPX 100 20 NOV 26 [AM] 8400/8500/7000/6900 CALL/PUT @22.20 LMT FIXED',
        'Nov Condor (exec 2026-08-26 13:41:08)',
      ),
      quarantinedOrder(
        'SELL -1 STRANGLE SPX 100 16 OCT 26 [AM] 8200/7200 CALL/PUT @114.20 LMT FIXED',
        'Oct Strangle (exec 2026-08-24 10:12:35)',
      ),
      quarantinedOrder(
        'BUY +2 BUTTERFLY SPX 100 18 DEC 26 [AM] 7700/7500/7300 PUT @18.90 LMT FIXED',
        'Dec Fly (exec 2026-08-28 10:41:12)',
      ),
      quarantinedOrder(
        'BUY +2 CALENDAR SPX 100 15 JAN 27 [AM]/18 DEC 26 [AM] 7400 PUT @21.55 LMT FIXED',
        'Jan Calendar (exec 2026-08-20 09:57:44)',
      ),
    ],
  },
]

/* ------------------------------------------------------------------ *
 * Derivation
 * ------------------------------------------------------------------ */

/** `underlying` is the spot of the leg's group axis. */
function legMark(spec: LegSpec, underlying: number, from: IsoDate, volShift = 0): number {
  const t = yearFraction(from, spec.expiry)
  const { strike, scale } = proxyOf(spec)
  if (t <= 0) return intrinsic(underlying, strike, spec.right) * scale
  const vol = Math.max(0.01, legIv(spec, t) + volShift)
  return (
    bsmPrice({
      spot: underlying,
      strike,
      t,
      vol,
      rate: RATE,
      divYield: divYieldOf(spec),
      right: spec.right,
    }) * scale
  )
}

/* ---------- shares and index units (0.10.0) ---------- */

const MAX_MODEL_UNITS = 100_000

interface UnitSpec {
  underlying: string
  qty: number
  /** Per share or point; absent = the level when the trade was opened. */
  avgCost?: number
}

/** Test seam: units held by a demo trade (the demo book has none of its
 *  own). `[]` takes them away; `resetMockTradeSource` clears them all. */
const mockTradeUnits = new Map<string, UnitSpec[]>()

export function setMockTradeUnits(
  tradeId: string,
  units: { underlying: string; qty: number; avg_cost?: number }[],
): void {
  if (units.length === 0) mockTradeUnits.delete(tradeId)
  else
    mockTradeUnits.set(
      tradeId,
      units.map((u) => ({
        underlying: u.underlying,
        qty: u.qty,
        ...(u.avg_cost === undefined ? {} : { avgCost: u.avg_cost }),
      })),
    )
}

function unitsOf(spec: TradeSpec): UnitSpec[] {
  return spec.units ?? mockTradeUnits.get(spec.id) ?? []
}

/** A product's price per share / point now: what `product_spots` or the spot
 *  says, so the row, the ticket and the graph agree. */
function unitLevelNow(product: string): number {
  return productSpot(product)
}

/** Dollars per unit at `price` on the group's axis: `L0 + (S − S0) / r`. */
function unitValue(product: string, price: number): number {
  return unitLevelNow(product) + (price - axisSpot(groupOf(product))) / unitRatio(product)
}

function unitAvgCost(unit: UnitSpec, spotAtOpen: number): number {
  return unit.avgCost ?? round2(spotAtOpen / unitRatio(unit.underlying))
}

function unitsDelta(units: readonly UnitSpec[]): number {
  return units.reduce((a, u) => a + u.qty / unitRatio(u.underlying), 0)
}

function addUnitDelta(greeks: Greeks, units: readonly UnitSpec[]): Greeks {
  return units.length === 0 ? greeks : { ...greeks, delta: greeks.delta + unitsDelta(units) }
}

/** A leg's mark at today's spot of its own group. */
function legMarkNow(spec: LegSpec, from: IsoDate = MOCK_TODAY): number {
  return legMark(spec, axisSpot(groupOf(spec.underlying ?? 'SPX')), from)
}

function legCostBasis(spec: LegSpec, spec_open: IsoDate, spotAtOpen: number): number {
  if (spec.avgCost !== undefined) return spec.avgCost
  const t = yearFraction(spec_open, spec.expiry)
  const { strike, scale } = proxyOf(spec)
  const vol = spec.underlying === 'ACME' ? acmeIv(strike, t) : surfaceIv(strike, spotAtOpen, t)
  const theo =
    bsmPrice({
      spot: spotAtOpen,
      strike,
      t,
      vol,
      rate: RATE,
      divYield: divYieldOf(spec),
      right: spec.right,
    }) * scale
  return Math.max(0.05, Number(theo.toFixed(2)))
}

/**
 * A bid/ask around a model mark. Shared by the book's legs and the chain so a
 * held contract quotes identically in the positions table and on the Model
 * tab.
 */
function quoteSides(mark: number, c: { underlying?: string } = {}): { bid: number; ask: number } {
  // Penny-priced listings (XSP's own, the stock) are far tighter than SPX's.
  const tight = isOwnXsp(c) || c.underlying === 'ACME'
  const spread = tight ? Math.max(0.02, mark * 0.02) : Math.max(0.4, mark * 0.03)
  return { bid: round2(Math.max(0.05, mark - spread / 2)), ask: round2(mark + spread / 2) }
}

/**
 * A contract's quote: its own, or — for an XSP leg with no XSP quote — the
 * SPXW contract at 10× the strike, quoted as the chain quotes it, ÷ 10.
 */
function quoteOf(spec: LegSpec, today: IsoDate): { mark: number; bid: number; ask: number } {
  if (spec.underlying === 'XSP' && !mockXspOwn) {
    const proxy = legMark({ ...spec, underlying: 'SPX', strike: proxyOf(spec).strike }, spot, today)
    const sides = quoteSides(proxy)
    return { mark: round2(proxy) / XSP_DIVISOR, bid: sides.bid / XSP_DIVISOR, ask: sides.ask / XSP_DIVISOR }
  }
  const mark = legMarkNow(spec, today)
  return { mark: round2(mark), ...quoteSides(mark, spec) }
}

function buildLeg(spec: LegSpec, trade: TradeSpec, today: IsoDate, asOf: string): Leg {
  const t = yearFraction(today, spec.expiry)
  const { strike, scale } = proxyOf(spec)
  const iv = legIv(spec, t)
  const quote = quoteOf(spec, today)
  const greeks =
    t > 0
      ? scaleGreeks(
          bsmGreeks({
            spot: axisSpot(groupOf(spec.underlying ?? 'SPX')),
            strike,
            t,
            vol: iv,
            rate: RATE,
            divYield: divYieldOf(spec),
            right: spec.right,
          }),
          scale,
        )
      : ZERO_GREEKS
  return {
    contract: contract(spec.expiry, spec.strike, spec.right, spec.root, spec.settlement, spec.underlying),
    qty: spec.qty,
    avg_cost: legCostBasis(spec, trade.opened_on, trade.spotAtOpen),
    ...quote,
    iv,
    greeks,
    dte: daysBetween(today, spec.expiry),
    quote_as_of: asOf,
    quote_source: quoteSourceName(),
    greeks_source: greeksSourceNow(),
    ...(spec.underlying === 'XSP' && !mockXspOwn ? { priced_from: 'SPXW' as const } : {}),
  }
}

/** SPX-point exposure of a proxied leg: `scale` × the proxy's greeks. */
function scaleGreeks(g: Greeks, scale: number): Greeks {
  return { delta: g.delta * scale, gamma: g.gamma * scale, theta: g.theta * scale, vega: g.vega * scale }
}

function round2(value: number): number {
  return Math.round(value * 100) / 100
}

// Gamma is dollars-of-delta per index point — routinely two orders of
// magnitude smaller than the other greeks for a single trade — while the
// strip renders it at 4 dp (`GREEK_DP.gamma` in `lib/format.ts`). Rounding
// it to 2 dp like the others quantises most single-trade gamma rows to a
// flat 0.
function round6(value: number): number {
  return Math.round(value * 1e6) / 1e6
}

function positionGreeks(legs: Leg[]): Greeks {
  return legs.reduce<Greeks>(
    (acc, leg) => {
      const f = leg.qty * leg.contract.multiplier
      return {
        delta: acc.delta + leg.greeks.delta * f,
        gamma: acc.gamma + leg.greeks.gamma * f,
        theta: acc.theta + leg.greeks.theta * f,
        vega: acc.vega + leg.greeks.vega * f,
      }
    },
    { ...ZERO_GREEKS },
  )
}

/** Σ leg vega x (REF_DTE / DTE_leg)^k — REF is a fixed 30 days, the
 *  server's default, so every row, selection and book shares it. */
function weightedVega(legs: Leg[]): number {
  return legs.reduce((acc, leg) => {
    const dte = Math.max(1, leg.dte)
    const weight = (WV_REFERENCE_DAYS / dte) ** WV_EXPONENT
    return acc + leg.greeks.vega * leg.qty * leg.contract.multiplier * weight
  }, 0)
}

function buildTrade(spec: TradeSpec, today: IsoDate, asOf: string): Trade {
  const legs = spec.legs.map((leg) => buildLeg(leg, spec, today, asOf))
  // Valued from the unrounded model price, not the two-decimal display mark,
  // so the dashboard total and the T+0 curve agree to the cent.
  const units: UnitHolding[] = unitsOf(spec).map((u) => ({
    underlying: u.underlying,
    qty: u.qty,
    avg_cost: unitAvgCost(u, spec.spotAtOpen),
    mark: round6(unitLevelNow(u.underlying)),
    greeks: { ...ZERO_GREEKS, delta: 1 / unitRatio(u.underlying) },
  }))
  const value =
    spec.legs.reduce((a, l) => a + legMarkNow(l, today) * l.qty * MULT, 0) +
    units.reduce((a, u) => a + unitLevelNow(u.underlying) * u.qty, 0)
  const basis =
    legs.reduce((a, l) => a + (l.avg_cost ?? 0) * l.qty * l.contract.multiplier, 0) +
    units.reduce((a, u) => a + (u.avg_cost ?? 0) * u.qty, 0)
  const structure = [
    ...units.map((u) => `${u.qty}x ${u.underlying} ${unitNoun(u.underlying, u.qty)}`),
    ...(spec.legs.length > 0 ? [spec.structure] : []),
  ].join(' · ')
  const pnlOpen = value - basis
  const pnlTotal = pnlOpen + spec.realized - spec.fees
  const cost = Math.abs(basis)
  const openDtes = legs.filter((l) => l.qty !== 0).map((l) => l.dte)
  const dte = openDtes.length > 0 ? Math.min(...openDtes) : null
  const end = spec.closed_on ?? today
  return {
    id: spec.id,
    name: spec.name,
    status: spec.status,
    opened_on: spec.opened_on,
    closed_on: spec.closed_on ?? null,
    dit: Math.max(0, daysBetween(spec.opened_on, end)),
    dte,
    structure: units.length > 0 ? structure : spec.structure,
    cost: round2(cost),
    value: round2(value),
    pnl_open: round2(pnlOpen),
    pnl_total: round2(pnlTotal),
    pnl_pct: cost > 0 ? round2((pnlTotal / cost) * 100) : null,
    realized: spec.realized,
    fees: spec.fees,
    greeks: addUnitDelta(positionGreeks(legs), unitsOf(spec)),
    weighted_vega: weightedVega(legs),
    staleness_secs: spec.status === 'closed' || (legs.length === 0 && units.length > 0) ? null : spec.staleness,
    staleness_partial: false,
    warnings: spec.warnings ?? [],
    legs,
    ...(units.length > 0 ? { units } : {}),
    greeks_source: legs.length > 0 ? greeksSourceNow() : { ...ALL_COMPUTED },
    // The mock book holds nothing past its expiry: every leg is live.
    expired_legs: [],
    quarantined: spec.quarantined ?? [],
  }
}

/**
 * The mock's own valuation instant — Monday 2026-08-31, 12:00 New York, the
 * Rust demo's pinned clock (`wingspan-app` `demo::clock`) — and its New York
 * day. Every date and instant the mock prices or reports comes from here,
 * never from the browser clock: the book holds fixed 2026 expiries, and
 * priced against a real `now` it rotted as the calendar moved (on 2026-10-17
 * the Oct Strangle expired under every test that read it). The browser clock
 * is left to the product itself — quote ages, the market banner — exactly as
 * it is against `wingspan-devserver serve --demo`.
 */
export const MOCK_NOW = '2026-08-31T16:00:00.000Z'
export const MOCK_TODAY: IsoDate = '2026-08-31'

function nowIso(): string {
  return MOCK_NOW
}

/** The group a trade is on: its legs', or SPX for a closed one with none. */
function groupOfSpec(spec: TradeSpec): string {
  return groupOf(spec.legs[0]?.underlying ?? unitsOf(spec)[0]?.underlying ?? 'SPX')
}

function tradesOf(status: TradeSpec['status'], group: string | null): Trade[] {
  const asOf = nowIso()
  return TRADE_SPECS.filter((s) => s.status === status && (group === null || groupOfSpec(s) === group)).map(
    (s) => buildTrade(s, MOCK_TODAY, asOf),
  )
}

/** The active group's; `null` asks for the whole book. */
function openTrades(group: string | null = mockGroup): Trade[] {
  return tradesOf('open', group)
}

function closedTrades(group: string | null = mockGroup): Trade[] {
  return tradesOf('closed', group)
}

/** As the server's 404 for an id on another group. */
function checkGroupIds(ids: readonly string[]): void {
  for (const id of ids) {
    const spec = TRADE_SPECS.find((s) => s.id === id)
    if (!spec) continue
    const group = groupOfSpec(spec)
    if (group !== mockGroup) {
      throw new MockProblem(
        404,
        'Not Found',
        `trade "${id}" is on ${group}; switch to ${group} to see it`,
        'not-found',
      )
    }
  }
}

function portfolioOf(trades: Trade[]): PortfolioStats {
  const allLegs = trades.flatMap((t) => t.legs)
  const allUnits = trades.flatMap((t) => t.units ?? [])
  return {
    count: trades.length,
    pnl_open: round2(trades.reduce((a, t) => a + t.pnl_open, 0)),
    pnl_total: round2(trades.reduce((a, t) => a + t.pnl_total, 0)),
    greeks: addUnitDelta(positionGreeks(allLegs), allUnits),
    weighted_vega: weightedVega(allLegs),
    weighted_vega_reference: WV_REFERENCE,
    greeks_source: allLegs.length > 0 ? greeksSourceNow() : { ...ALL_COMPUTED },
  }
}

/* ------------------------------------------------------------------ *
 * Market snapshot
 * ------------------------------------------------------------------ */

const DEGRADED = [
  `Schwab: token file missing (schwab.token_path = ${MOCK_TOKEN_PATH})`,
  'yfinance quotes are ~15 min delayed',
]

function xspSpotQuote(): SpotQuote {
  return {
    symbol: 'XSP',
    last: productSpot('XSP'),
    change: round2(XSP_CHANGE + (spot - BASE_SPOT) / XSP_DIVISOR),
    as_of: nowIso(),
  }
}

/** Why the active group's numbers are less than they could be. */
function degradedNow(): string[] {
  const out = mockGreeksMode === 'thetadata' ? [] : [...DEGRADED]
  if (mockGroup === 'SPX' && !mockXspOwn) {
    out.push(
      `XSP priced from SPX (no XSP quotes from ${quoteSourceName()})`,
      `XSP level taken as SPX ÷ 10 (no XSP level from ${quoteSourceName()})`,
    )
  }
  if (mockGroup !== 'SPX' && mockDelayedStock) {
    out.push(`${mockGroup} price is 15 minutes delayed (your Theta Data stock plan)`)
  }
  return out
}

export function mockSnapshot(): MarketSnapshot {
  return {
    as_of: nowIso(),
    // The mock ladder is live-ish: nothing behind it is older than the refresh.
    data_as_of: nowIso(),
    spot_source: quoteSourceName(),
    option_source: quoteSourceName(),
    degraded: degradedNow(),
    spot: {
      symbol: mockGroup,
      last: round2(axisSpot(mockGroup)),
      change: mockGroup === 'ACME' ? ACME_CHANGE : round2(spotChange),
      as_of: nowIso(),
    },
    quote_count: TRADE_SPECS.filter((s) => groupOfSpec(s) === mockGroup).reduce((a, s) => a + s.legs.length, 0),
    market_open: true,
    greeks_mode: mockGreeksMode,
    product_spots: mockGroup === 'SPX' && mockXspOwn ? [xspSpotQuote()] : [],
  }
}

/* ------------------------------------------------------------------ *
 * Underlying stats (0.10.0)
 * ------------------------------------------------------------------ */

const IV_DAYS = 30

/** `GET /underlying/stats` — the fixture's day range (from the last and the
 *  change) and the mock surface's ATM vol at 30 days. */
function mockUnderlyingStats(product: string): UnderlyingStats {
  const products = productsOf(mockGroup)
  if (!products.includes(product)) {
    throw badRequest(`a quote must be on ${products.join(' or ')}, not ${product}`)
  }
  const quote =
    product === 'XSP'
      ? mockXspOwn
        ? xspSpotQuote()
        : { last: spot / XSP_DIVISOR, change: spotChange / XSP_DIVISOR }
      : { last: productSpot(product), change: mockGroup === 'ACME' ? ACME_CHANGE : spotChange }
  const open = quote.last - quote.change + 0.25 * quote.change
  // One expiration per date, PM preferred; none under a week out.
  const byDate = new Map<IsoDate, ChainExpiry>()
  for (const e of mockExpirations(MOCK_TODAY, product)) {
    if (e.dte >= 7 && (!byDate.has(e.expiry) || e.settlement === 'pm')) byDate.set(e.expiry, e)
  }
  const listed = [...byDate.values()].sort((a, b) => a.dte - b.dte)
  const below = listed.filter((e) => e.dte <= IV_DAYS).at(-1)
  const above = listed.find((e) => e.dte > IV_DAYS)
  const picked = below?.dte === IV_DAYS ? [below] : [below, above].filter((e) => e !== undefined)
  const t = IV_DAYS / 365
  const iv =
    mockGroup === 'ACME'
      ? acmeIv(ACME_SPOT, t)
      : surfaceIv(spot, BASE_SPOT, t) + (product === 'XSP' && mockXspOwn ? XSP_VOL_OFFSET : 0)
  return {
    underlying: product,
    as_of: nowIso(),
    open: round2(open),
    high: round2(Math.max(open, quote.last) + 0.004 * quote.last),
    low: round2(Math.min(open, quote.last) - 0.004 * quote.last),
    session: MOCK_TODAY,
    iv: picked.length > 0 ? iv : null,
    iv_days: IV_DAYS,
    iv_expiries: picked.map((e) => e.expiry),
    iv_source: picked.length > 0 ? quoteSourceName() : null,
  }
}

/* ------------------------------------------------------------------ *
 * Risk graph
 * ------------------------------------------------------------------ */

interface FlatLeg extends LegSpec {
  tradeId: string
}

function selectedSpecs(ids: string[]): TradeSpec[] {
  const wanted = new Set(ids)
  return TRADE_SPECS.filter((s) => wanted.has(s.id))
}

function flatten(specs: TradeSpec[]): FlatLeg[] {
  return specs.flatMap((s) => s.legs.map((l) => ({ ...l, tradeId: s.id })))
}

/**
 * The price grid a request asks for.
 *
 * The absolute branch is not just the 'abs' range mode: it is also what the
 * graph's *view* query sends while the trader is zoomed or panned — a tile
 * around the visible window, at up to the server's own 2001-point cap. Both
 * have to work here, or `just dev-ui` and the component tests would be
 * drawing something the real app never draws.
 */
function priceGrid(legs: FlatLeg[], req: RiskGraphRequest, refSpot: number): number[] {
  const points = Math.max(3, Math.min(2001, req.points || 241))
  let min: number
  let max: number
  const range = req.price_range
  if (range && 'min' in range) {
    min = range.min
    max = range.max
  } else {
    const pct = range && 'pct' in range ? range.pct : null
    if (pct !== null) {
      min = refSpot * (1 - pct)
      max = refSpot * (1 + pct)
    } else if (legs.length > 0) {
      const strikes = legs.map((l) => proxyOf(l).strike)
      min = Math.min(Math.min(...strikes) * 0.95, refSpot * 0.9)
      max = Math.max(Math.max(...strikes) * 1.05, refSpot * 1.1)
    } else {
      min = refSpot * 0.9
      max = refSpot * 1.1
    }
  }
  if (!(max > min)) {
    min = refSpot * 0.9
    max = refSpot * 1.1
  }
  const step = (max - min) / (points - 1)
  const uniform = Array.from({ length: points }, (_, i) => round2(min + i * step))
  // The server's grid is the uniform samples plus spot (exactly the `spot`
  // the response reports) and every leg's proxy strike inside the range,
  // inserted in order — so the expiration kink sits on a node and "at spot"
  // reads the spot sample itself. Mirrored here so the component tests and
  // `just dev-ui` exercise the same non-uniform shape (docs/IPC.md).
  const lo = uniform[0]!
  const hi = uniform[uniform.length - 1]!
  const nodes = [round2(refSpot), ...legs.map((leg) => proxyOf(leg).strike)].filter(
    (price) => Number.isFinite(price) && price >= lo && price <= hi,
  )
  return [...new Set([...uniform, ...nodes])].sort((a, b) => a - b)
}

/** A resolved graph date: the calendar day, and whether the spec named an
 *  expiration — `expiry:` always does, as on the server (`resolve_date`),
 *  whether or not any leg here expires that day. */
export interface GraphDay {
  date: IsoDate
  expiry: boolean
}

/** The `expiry:<date>` specs before the valuation day: the server drops
 *  them (that expiration has closed) with a `stale_graph_date` warning. */
export function droppedGraphDates(specs: RiskGraphRequest['dates']): string[] {
  return (specs ?? []).filter((raw) => raw.startsWith('expiry:') && raw.slice('expiry:'.length) < MOCK_TODAY)
}

/** Resolve `today` | `+45d` | `expiry:2026-10-16` against the preset default.
 *  A past `expiry:` spec is dropped (see `droppedGraphDates`); a requested
 *  list left with nothing draws today alone, as the server does. */
export function resolveGraphDays(requested: RiskGraphRequest['dates'], legs: FlatLeg[]): GraphDay[] {
  const today = MOCK_TODAY
  const dropped = new Set(droppedGraphDates(requested))
  const specs = requested?.filter((raw) => !dropped.has(raw)) ?? null
  if (dropped.size > 0 && specs !== null && specs.length === 0) return [{ date: today, expiry: false }]
  const expiries = [...new Set(legs.map((l) => l.expiry))].sort()
  const front = expiries[0]
  const dedupe = (days: GraphDay[]): GraphDay[] => {
    const byDate = new Map<IsoDate, GraphDay>()
    // Two specs on one day keep the expiration reading, as the server does.
    for (const day of days) {
      const expiry = day.expiry || (byDate.get(day.date)?.expiry ?? false)
      byDate.set(day.date, { date: day.date, expiry })
    }
    return [...byDate.values()].sort((a, b) => a.date.localeCompare(b.date))
  }
  if (specs && specs.length > 0) {
    return dedupe(
      specs.map((raw) => {
        if (raw === 'today') return { date: today, expiry: false }
        if (raw.startsWith('expiry:')) return { date: raw.slice('expiry:'.length), expiry: true }
        const m = /^\+(\d+)d$/.exec(raw)
        return { date: m ? addDays(today, Number(m[1])) : raw, expiry: false }
      }),
    )
  }
  if (!front) return [{ date: today, expiry: false }]
  const dte = Math.max(1, daysBetween(today, front))
  const preset = [0, Math.round(dte * 0.25), Math.round(dte * 0.5), Math.round(dte * 0.75), dte - 1]
  const days: GraphDay[] = preset.map((d) => ({ date: addDays(today, Math.max(0, d)), expiry: false }))
  days.push({ date: front, expiry: true })
  return dedupe(days)
}

/** The calendar days alone — what the what-if and the tests look at. */
export function resolveGraphDates(specs: RiskGraphRequest['dates'], legs: FlatLeg[]): IsoDate[] {
  return resolveGraphDays(specs, legs).map((day) => day.date)
}

function lineKind(day: GraphDay, today: IsoDate): RiskLineKind {
  if (day.expiry) return 'expiry'
  return day.date === today ? 't0' : 'tplus'
}

/**
 * Mirrors the server's `line_key`: a stable identity per line, since two lines
 * can legitimately land on the same date (0-DTE puts T+0 and expiry together).
 */
function lineKeyLabel(
  kind: RiskLineKind,
  date: IsoDate,
  today: IsoDate,
  front: IsoDate | null,
): { key: string; label: string } {
  if (kind === 't0') return { key: 't0', label: 'T+0' }
  if (kind === 'tplus') {
    const offset = daysBetween(today, date)
    return { key: `t+${offset}`, label: `T+${offset}` }
  }
  // The bare `expiry` key is the live front's expiration line alone, as on
  // the server: a later expiration drawn without it keeps `expiry:<date>`.
  const key = date === front ? 'expiry' : `expiry:${date}`
  return { key, label: `Exp ${date}` }
}

function curveFor(
  legs: FlatLeg[],
  prices: number[],
  date: IsoDate,
  req: RiskGraphRequest,
  basisAdjust: number,
  units: readonly UnitSpec[] = [],
): number[] {
  return prices.map((price) => {
    let value = 0
    for (const leg of legs) {
      const shift = (req.vol_shift ?? 0) + (req.vol_shift_by_expiry?.[leg.expiry] ?? 0)
      const t = yearFraction(date, leg.expiry)
      const { strike, scale } = proxyOf(leg)
      const v =
        t <= 0
          ? intrinsic(price, strike, leg.right)
          : bsmPrice({
              spot: price,
              strike,
              t,
              vol: Math.max(0.01, legIv(leg, t) + shift),
              rate: RATE,
              divYield: divYieldOf(leg),
              right: leg.right,
            })
      value += v * scale * leg.qty * MULT
    }
    for (const unit of units) value += unit.qty * unitValue(unit.underlying, price)
    return round2(value + basisAdjust)
  })
}

/**
 * T+0 greeks over the price grid, built from the same `bsmGreeks` bumps the
 * leg marks already use (see the file header) rather than a second,
 * hand-rolled bump size — that is what keeps this internally consistent with
 * `curveFor` instead of merely close to it.
 */
function t0GreeksFor(
  legs: FlatLeg[],
  prices: number[],
  today: IsoDate,
  req: RiskGraphRequest,
  units: readonly UnitSpec[] = [],
): RiskGreeks | null {
  const delta = new Array(prices.length).fill(unitsDelta(units))
  const gamma = new Array(prices.length).fill(0)
  const theta = new Array(prices.length).fill(0)
  const vega = new Array(prices.length).fill(0)
  const weighted_vega = new Array(prices.length).fill(0)

  for (const leg of legs) {
    const t = yearFraction(today, leg.expiry)
    if (!(t > 0)) continue
    const shift = (req.vol_shift ?? 0) + (req.vol_shift_by_expiry?.[leg.expiry] ?? 0)
    const proxy = proxyOf(leg)
    const vol = Math.max(0.01, legIv(leg, t) + shift)
    const legDte = Math.max(1, daysBetween(today, leg.expiry))
    const weight = Math.pow(WV_REFERENCE_DAYS / legDte, WV_EXPONENT)
    const scale = leg.qty * MULT * proxy.scale
    prices.forEach((price, i) => {
      const g = bsmGreeks({
        spot: price,
        strike: proxy.strike,
        t,
        vol,
        rate: RATE,
        divYield: divYieldOf(leg),
        right: leg.right,
      })
      delta[i] += g.delta * scale
      gamma[i] += g.gamma * scale
      theta[i] += g.theta * scale
      vega[i] += g.vega * scale
      weighted_vega[i] += g.vega * scale * weight
    })
  }

  return {
    key: 't0',
    delta: delta.map(round2),
    gamma: gamma.map(round6),
    theta: theta.map(round2),
    vega: vega.map(round2),
    weighted_vega: weighted_vega.map(round2),
    weighted_vega_reference: WV_REFERENCE,
  }
}

function basisFor(specs: TradeSpec[], includeRealized: boolean): number {
  let adjust = 0
  for (const spec of specs) {
    for (const leg of spec.legs) {
      adjust -= legCostBasis(leg, spec.opened_on, spec.spotAtOpen) * leg.qty * MULT
    }
    for (const unit of unitsOf(spec)) adjust -= unitAvgCost(unit, spec.spotAtOpen) * unit.qty
    if (includeRealized) adjust += spec.realized - spec.fees
  }
  return adjust
}

function breakevensOf(prices: number[], pnl: number[]): number[] {
  const out: number[] = []
  for (let i = 1; i < prices.length; i += 1) {
    const a = pnl[i - 1]
    const b = pnl[i]
    const pa = prices[i - 1]
    const pb = prices[i]
    if (a === undefined || b === undefined || pa === undefined || pb === undefined) continue
    if (a === 0) out.push(pa)
    else if ((a < 0 && b > 0) || (a > 0 && b < 0)) {
      out.push(round2(pa + ((pb - pa) * (0 - a)) / (b - a)))
    }
  }
  return out
}

/** Lognormal P(profit at the terminal date) integrated over the profitable
 *  price regions. `null` where the engine's `probability_of_profit` answers
 *  `None`: no time left to the terminal date, no positive vol, or fewer than
 *  two prices — never a 0 that reads as "certain loss". */
function probabilityOfProfit(
  prices: number[],
  pnl: number[],
  t: number,
  iv: number,
  refSpot: number,
): number | null {
  if (!(t > 0) || !(iv > 0) || prices.length < 2 || prices.length !== pnl.length) return null
  const drift = (RATE - DIV - 0.5 * iv * iv) * t
  const sd = iv * Math.sqrt(t)
  const cdf = (price: number): number => {
    if (price <= 0) return 0
    return normCdf((Math.log(price / refSpot) - drift) / sd)
  }
  let p = 0
  for (let i = 1; i < prices.length; i += 1) {
    const a = pnl[i - 1]
    const b = pnl[i]
    const pa = prices[i - 1]
    const pb = prices[i]
    if (a === undefined || b === undefined || pa === undefined || pb === undefined) continue
    if ((a + b) / 2 > 0) p += cdf(pb) - cdf(pa)
  }
  // Mass beyond the plotted range keeps the sign of the nearest endpoint.
  const first = pnl[0]
  const last = pnl[pnl.length - 1]
  const lo = prices[0]
  const hi = prices[prices.length - 1]
  if (first !== undefined && first > 0 && lo !== undefined) p += cdf(lo)
  if (last !== undefined && last > 0 && hi !== undefined) p += 1 - cdf(hi)
  return Math.min(1, Math.max(0, p))
}

/**
 * The trades a graph request covers, plus the model position when it carries
 * modeled legs. `trade_ids: []` with a model is the model alone — the
 * server's rule (`service::positions_with_model`); without a model the mock
 * keeps treating an empty list as nothing, as it always has.
 */
function graphSpecs(
  tradeIds: readonly string[],
  modelLegs: ModelLegDto[] | undefined,
  modelUnits: ModelUnit[] | undefined,
): TradeSpec[] {
  const model = modelSpecFrom(modelLegs, modelUnits)
  const trades = selectedSpecs([...tradeIds])
  return model === null ? trades : [...trades, model]
}

export function mockRiskGraph(req: RiskGraphRequest): RiskGraphResponse {
  checkGroupIds(req.trade_ids)
  const spot = axisSpot(mockGroup)
  // ATM vol of the group on screen.
  const atmIv = (price: number, t: number): number =>
    mockGroup === 'ACME' ? acmeIv(price, t) : surfaceIv(price, BASE_SPOT, t)
  const specs = graphSpecs(req.trade_ids, req.model_legs, req.model_units)
  const legs = flatten(specs).filter((l) => l.qty !== 0)
  const units = specs.flatMap(unitsOf)
  /** No front expiry to hang anything on (§ units only). */
  const unitsOnly = legs.length === 0 && units.length > 0
  const today = MOCK_TODAY
  // A spot override re-centres the scenario without moving the live tape.
  const refSpot = req.spot_override ?? spot
  const prices = priceGrid(legs, req, refSpot)
  const expiries = [...new Set(legs.map((l) => l.expiry))].sort()
  const days = resolveGraphDays(req.dates, legs)
  const includeRealized = req.include_realized !== false
  const adjust = basisFor(specs, includeRealized)

  // The mock has no settlement instants: an expiry dated today counts as
  // live, as it does on the server until its settlement.
  const frontExpiry = expiries.find((expiry) => expiry >= today) ?? expiries[0] ?? null
  const lines: RiskLine[] = days.map(({ date, ...day }) => {
    const kind = lineKind({ date, ...day }, today)
    return {
      date,
      kind,
      ...lineKeyLabel(kind, date, today, frontExpiry),
      pnl: curveFor(legs, prices, date, req, adjust, units),
    }
  })

  // The overlay decomposes the T+0 curve (or the first line, when the trader
  // has edited T+0 out of the date list), so it is emitted for that line.
  const overlay = lines.find((l) => l.kind === 't0') ?? lines[0]
  // Greeks only exist for an actual T+0 line — no synthesizing them for a
  // book where the trader has edited T+0 out of the date list.
  const t0Line = lines.find((l) => l.kind === 't0')
  const t0_greeks = t0Line ? t0GreeksFor(legs, prices, today, req, units) : null
  const per_trade = specs.map((spec) => {
    const specLegs = flatten([spec]).filter((l) => l.qty !== 0)
    return {
      trade_id: spec.id,
      date: overlay?.date ?? today,
      key: overlay?.key ?? 't0',
      pnl: curveFor(
        specLegs,
        prices,
        overlay?.date ?? today,
        req,
        basisFor([spec], includeRealized),
        unitsOf(spec),
      ),
    }
  })

  const breakevens: Record<string, number[]> = Object.fromEntries(
    lines.map((line) => [line.key, breakevensOf(prices, line.pnl)]),
  )

  // The terminal line every response-level readout is read from: the live
  // front's (canonical) expiration line; when the dates do not draw it, the
  // same line measured off-screen (`drawn: false`) so the header still
  // describes the front expiration. With no legs there is none (`null`, as
  // on the server) and the readouts fall back to the last line drawn.
  const canonical = lines.find((l) => l.key === 'expiry')
  let terminal: RiskTerminal | null = null
  let reference: number[] = []
  if (canonical) {
    reference = canonical.pnl
    terminal = {
      key: canonical.key,
      date: canonical.date,
      kind: canonical.kind,
      drawn: true,
      analysis_breakevens: breakevensOf(prices, reference),
    }
  } else if (legs.length > 0 && frontExpiry !== null) {
    reference = curveFor(legs, prices, frontExpiry, req, adjust, units)
    breakevens.expiry = breakevensOf(prices, reference)
    terminal = { key: 'expiry', date: frontExpiry, kind: 'expiry', drawn: false, analysis_breakevens: breakevens.expiry }
  } else {
    reference = lines[lines.length - 1]?.pnl ?? []
  }

  const front = frontExpiry ?? today
  const tFront = yearFraction(today, front)
  // No legs, no front, no vol: null, as the engine answers (`Option`), never 0.
  const frontAtmIv = frontExpiry === null ? null : atmIv(refSpot, Math.max(tFront, 0.02))
  const bandIv = frontAtmIv ?? atmIv(refSpot, 0.02)
  const sd = bandIv * Math.sqrt(Math.max(tFront, 1 / 365))
  const drift = -0.5 * bandIv * bandIv * Math.max(tFront, 1 / 365)
  const tTerminal = terminal ? yearFraction(today, terminal.date) : 0
  const droppedWarnings: Warning[] = droppedGraphDates(req.dates).map((raw) => ({
    severity: 'info',
    code: DROPPED_DATE_WARNING,
    message: `${raw} has already closed; the line was dropped from the graph`,
    trade_id: null,
    contract: null,
  }))

  return {
    as_of: nowIso(),
    spot: round2(refSpot),
    prices,
    lines,
    t0_greeks,
    per_trade,
    // One entry per line key, as the server answers; `expiry` (the live front's
    // expiration line) is the one the chart marks and the header reads.
    breakevens,
    max_profit_on_range: reference.length > 0 ? round2(Math.max(...reference)) : 0,
    max_loss_on_range: reference.length > 0 ? round2(Math.min(...reference)) : 0,
    pop: frontAtmIv === null ? null : probabilityOfProfit(prices, reference, tTerminal, frontAtmIv, refSpot),
    sigma_bands: unitsOnly
      ? { one: [round2(refSpot), round2(refSpot)], two: [round2(refSpot), round2(refSpot)] }
      : {
          one: [round2(refSpot * Math.exp(drift - sd)), round2(refSpot * Math.exp(drift + sd))],
          two: [
            round2(refSpot * Math.exp(drift - 2 * sd)),
            round2(refSpot * Math.exp(drift + 2 * sd)),
          ],
        },
    front_atm_iv: frontAtmIv,
    front_expiry: frontExpiry,
    terminal,
    // Same per-trade warnings the trade list carries — a demo stand-in for the
    // server's model-side iv_solve_failed/missing_quote warnings — plus one
    // per dropped date spec.
    warnings: [...specs.flatMap((s) => s.warnings ?? []), ...droppedWarnings],
  }
}

export function mockWhatIf(req: WhatIfRequest): WhatIfResponse {
  // The server refuses a date before its valuation date: there is no "past"
  // to reprice at — an expiry already settled is banked cash.
  if (typeof req?.date === 'string' && req.date < MOCK_TODAY) {
    throw outOfRange(`a what-if date (${req.date}) before the valuation date ${MOCK_TODAY}`)
  }
  checkGroupIds(req.trade_ids)
  const specs = graphSpecs(req.trade_ids, req.model_legs, req.model_units)
  const legs = flatten(specs).filter((l) => l.qty !== 0)
  const units = specs.flatMap(unitsOf)
  let value = units.reduce((a, u) => a + u.qty * unitValue(u.underlying, req.price), 0)
  const greeks: Greeks = { ...ZERO_GREEKS, delta: unitsDelta(units) }
  for (const leg of legs) {
    const t = yearFraction(req.date, leg.expiry)
    // The surface at the leg's own `t`, as `legMark` and `curveFor` read it:
    // a floor here (it once was 0.02y) repriced every leg inside a week of
    // expiry off a different vol, and at-spot-today stopped landing on
    // `pnl_total`. `surfaceIv` floors `t` itself.
    const { strike, scale } = proxyOf(leg)
    // The per-expiry shift on top of the global one, exactly as `curveFor`
    // applies the risk-graph request's.
    const shift = (req.vol_shift ?? 0) + (req.vol_shift_by_expiry?.[leg.expiry] ?? 0)
    const vol = Math.max(0.01, legIv(leg, t) + shift)
    const input = {
      spot: req.price,
      strike,
      t,
      vol,
      rate: RATE,
      divYield: divYieldOf(leg),
      right: leg.right,
    }
    value += (t <= 0 ? intrinsic(req.price, strike, leg.right) : bsmPrice(input)) * scale * leg.qty * MULT
    if (t > 0) {
      const g = bsmGreeks(input)
      const f = leg.qty * MULT * scale
      greeks.delta += g.delta * f
      greeks.gamma += g.gamma * f
      greeks.theta += g.theta * f
      greeks.vega += g.vega * f
    } else {
      // At or past settlement the greeks are intrinsic's (IPC.md §what_if):
      // delta 0 or ±1 per contract, ±0.5 exactly at the strike; no gamma,
      // theta or vega.
      const slope =
        leg.right === 'call'
          ? req.price > strike
            ? 1
            : req.price === strike
              ? 0.5
              : 0
          : req.price < strike
            ? -1
            : req.price === strike
              ? -0.5
              : 0
      greeks.delta += slope * leg.qty * MULT * scale
    }
  }
  return { pnl: round2(value + basisFor(specs, req.include_realized !== false)), greeks }
}

/* ------------------------------------------------------------------ *
 * Reconciliation / warnings / config
 * ------------------------------------------------------------------ */

/** A mocked Friday statement, two days after the demo book's last fill. */
const STATEMENT_AS_OF = '2026-08-28'

/** The one contract the statement and the trade files disagree about. */
const NETTED_TOS_CODE = 'SPX270115P7400'

function mockReconciliation(): ReconciliationResponse {
  const totals = new Map<string, number>()
  for (const spec of TRADE_SPECS) {
    if (spec.status !== 'open') continue
    for (const leg of spec.legs) {
      const code = tosCode(leg.root ?? 'SPX', leg.expiry, leg.right, leg.strike)
      totals.set(code, (totals.get(code) ?? 0) + leg.qty)
    }
  }
  const rows: ReconciliationRow[] = [...totals.entries()]
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([tos_code, trades_qty]) => {
      // The account netted one JAN 7400 put away against Aug Hedge's close,
      // so the statement is one short of what Jan Calendar's legs claim.
      const statement_qty = tos_code === NETTED_TOS_CODE ? trades_qty - 1 : trades_qty
      return {
        tos_code,
        statement_qty,
        trades_qty,
        status: statement_qty === trades_qty ? 'match' : 'qty_mismatch',
      }
    })
  // A MAR 27 box spread nobody claims — informational, not an error.
  for (const [code, qty] of [
    ['SPX270319C7000', 1],
    ['SPX270319C7100', -1],
    ['SPX270319P7100', 1],
    ['SPX270319P7000', -1],
  ] as const) {
    rows.push({ tos_code: code, statement_qty: qty, trades_qty: 0, status: 'unassigned' })
  }
  return {
    statement_as_of: STATEMENT_AS_OF,
    rows,
    note: 'Per-trade attribution intentionally differs from broker/tax lots.',
    // The mock always has a canned statement to reconcile against; the
    // sheet-source honestly-empty case is only real off a live server.
    source_note: null,
  }
}

const GLOBAL_WARNINGS: Warning[] = [
  {
    severity: 'warn',
    code: 'unassigned_account_position',
    message:
      'The 2026-08-28 statement lists a 19 MAR 27 7000/7100 box (4 legs) that no trade file claims. Reported, never netted.',
    trade_id: null,
    contract: 'SPX270319C7000',
  },
  {
    severity: 'info',
    code: 'statement_date_disagreement',
    message:
      'Statement header says "since 8/26/26 through 8/27/26" but every row is dated 8/28/26; as_of taken from the rows.',
    trade_id: null,
    contract: null,
  },
  {
    severity: 'info',
    code: 'statement_section_skipped',
    message:
      'Skipped non-option sections: Futures Statements, Forex Statements, Equities. A stray "Total Cash" row between sections was ignored.',
    trade_id: null,
    contract: null,
  },
]

function allWarnings(): Warning[] {
  const perTrade = TRADE_SPECS.flatMap((s) => s.warnings ?? [])
  return [...perTrade, ...GLOBAL_WARNINGS].sort(
    (a, b) => severityRank(b.severity) - severityRank(a.severity),
  )
}

function severityRank(severity: Warning['severity']): number {
  return severity === 'error' ? 2 : severity === 'warn' ? 1 : 0
}

/**
 * The same shape `app_config` answers with — field for field with
 * `web/e2e/fixtures/contract/config.json`, including the `resolved` block the
 * Resolved config card renders. Only the values are invented.
 */
const MOCK_CONFIG: ConfigResponse = {
  trades: {
    cache: true,
    csv_path: '',
    fetch_timeout_secs: 20,
    poll_secs: 0,
    // Deprecated, unread, still typed — the config-file field is only ever
    // reported back as null in the mock.
    root: null,
    sheet_url: '',
    statement_timezone: null,
    tab: 'Legs',
    timezone: null,
  },
  schwab: {
    token_path: MOCK_TOKEN_PATH,
    token_config: null,
    token_config_key: 'paths.token_file',
    env_file: null,
    app_key_env: 'SCHWAB_APP_KEY',
    app_secret_env: 'SCHWAB_APP_SECRET',
    refresh: true,
  },
  tastytrade: {
    enabled: false,
    env_file: null,
    client_id_env: 'TASTYTRADE_CLIENT_ID',
    client_secret_env: 'TASTYTRADE_CLIENT_SECRET',
    refresh_token_env: 'TASTYTRADE_REFRESH_TOKEN',
    sandbox: false,
    delayed: false,
    api_version: '20250904',
  },
  thetadata: {
    enabled: true,
    base_url: 'http://127.0.0.1:25503/v3',
    greeks: 'computed',
  },
  yfinance: { python: '.venv/bin/python', script: null, enabled: true },
  market: {
    // The built-in default ladders (0.8.0): Theta Data first.
    spot_sources: ['thetadata', 'schwab', 'tastytrade', 'yfinance', 'cache'],
    option_sources: ['thetadata', 'schwab', 'tastytrade', 'yfinance', 'cache', 'statement'],
    refresh_secs_open: 15,
    refresh_secs_closed: 300,
    pause_when_hidden: false,
    state_dir: MOCK_STATE_DIR,
  },
  pricing: {
    risk_free_rate: RATE,
    dividend_yield: DIV,
    weighted_vega: { reference: WV_REFERENCE, exponent: WV_EXPONENT },
  },
  risk_graph: { points: 241, range_pct: 0.1, tplus_preset: 'quarters' },
  resolved: {
    source: {
      kind: 'demo',
      label: 'fixtures/demo/legs.csv',
      tab: null,
      fetched_at: nowIso(),
      stale: false,
    },
    state_dir: MOCK_STATE_DIR,
    valuation_date: MOCK_TODAY,
    demo: false,
    version: '0.1.0-mock',
    provider_notes: [],
  },
  '//': 'mock configuration — every value here is invented',
}

/* ------------------------------------------------------------------ *
 * The trade source (sheet / CSV)
 *
 * The mock never parses a real CSV or fetches a real sheet — it fabricates a
 * plausible probe/commit response from its own canned book (`TRADE_SPECS`),
 * so the dialog and status bar can be developed and tested without a Rust
 * backend. Validation mirrors decisions 1-5 of the trade-source plan closely
 * enough to exercise every SPA branch, not to be a parser.
 * ------------------------------------------------------------------ */

/** The full column set `Check` reports finding on a well-formed Legs sheet
 *  or CSV — matches `docs/DATA-FORMATS.md`'s Legs contract. */
const MOCK_TRADE_SOURCE_COLUMNS = [
  'Trade',
  'Side',
  'Qty',
  'OCC Symbol',
  'Opened',
  'Open Price',
  'Closed',
  'Close Price',
  'Status',
  'Fees',
  'Mark',
  'Expiry',
  '#',
  'Key',
]

/** The chosen sheet or CSV, if any. `null` falls back to the demo book. */
let mockSource: {
  kind: 'sheet' | 'csv'
  label: string
  tab: string | null
  path: string | null
  chosen_at: string
  /** Set when the CSV is a model account's file. */
  accountId?: string
} | null = null

/** Recently forgotten trade sources, most-recent-first (cap 5, de-duplicated by label). */
const MOCK_RECENT_SOURCES: RecentSource[] = []

/** Test seam: forget any chosen trade source and its recent list, as a fresh boot would. */
export function resetMockTradeSource(): void {
  resetMockUnderlying()
  mockSource = null
  MOCK_RECENT_SOURCES.length = 0
  resetMockAccounts()
  mockTradeUnits.clear()
}

function totalLegs(): number {
  return TRADE_SPECS.reduce((a, s) => a + s.legs.length, 0)
}

function tradeSourceResponse(): TradeSourceResponse {
  if (mockSource === null) {
    return {
      kind: 'demo',
      label: 'fixtures/demo/legs.csv',
      tab: null,
      path: 'fixtures/demo/legs.csv',
      open_trades: openTrades(null).length,
      closed_trades: closedTrades(null).length,
      legs: totalLegs(),
      rows_skipped: 0,
      chosen_at: null,
      fetched_at: nowIso(),
      stale: false,
      detail: null,
      auto_refresh_secs: null,
      recent: [...MOCK_RECENT_SOURCES],
      account: null,
    }
  }
  const model = activeModel()
  const counts = model ? bookCounts(model) : null
  return {
    kind: mockSource.kind,
    label: mockSource.label,
    tab: mockSource.tab,
    path: mockSource.path,
    open_trades: counts ? counts.open : openTrades(null).length,
    closed_trades: counts ? counts.closed : closedTrades(null).length,
    legs: counts ? counts.legs : totalLegs(),
    rows_skipped: 0,
    chosen_at: mockSource.chosen_at,
    fetched_at: nowIso(),
    stale: false,
    detail: null,
    auto_refresh_secs: null,
    recent: [...MOCK_RECENT_SOURCES],
    account: activeAccount(),
  }
}

/** A bare spreadsheet id: no host, just a long opaque token. */
function isBareSheetId(value: string): boolean {
  return /^[A-Za-z0-9_-]{20,}$/.test(value)
}

/**
 * Validates a probe/commit request the way the real server would (see
 * decisions 4-5 of the trade-source plan), throwing the matching 422
 * `MockProblem`. Returns what a successful commit would record.
 */
function resolveTradeSource(
  source: TradeSourceRequest,
): { label: string; tab: string | null; missingColumns: boolean } {
  if (source.kind === 'manual') {
    throw new MockProblem(
      422,
      'Unprocessable Entity',
      'manual leg entry is not built yet',
      'invalid-trade-source',
    )
  }
  if (source.kind === 'sheet') {
    const { url, tab } = source
    if (!url.includes('docs.google.com') && !isBareSheetId(url)) {
      throw new MockProblem(
        422,
        'Unprocessable Entity',
        'that is not a Google Sheets link',
        'invalid-trade-source',
      )
    }
    if (url.includes('not-shared')) {
      throw new MockProblem(
        422,
        'Unprocessable Entity',
        'that spreadsheet is not shared — in Google Sheets choose Share → Anyone with the link → Viewer',
        'sheet-not-shared',
      )
    }
    if (tab !== undefined && tab !== '' && tab !== 'Legs') {
      throw new MockProblem(
        422,
        'Unprocessable Entity',
        `no tab called "${tab}" in that spreadsheet`,
        'sheet-tab-not-found',
      )
    }
    return { label: MOCK_SHEET_LABEL, tab: tab || 'Legs', missingColumns: false }
  }
  const { path } = source
  if (!path.endsWith('.csv')) {
    throw new MockProblem(422, 'Unprocessable Entity', 'that file is not a CSV', 'invalid-trade-source')
  }
  return { label: path, tab: null, missingColumns: path.includes('missing-columns') }
}

/** `POST /trades/source/probe` — validate-only preview: nothing is
 *  persisted, loaded or fetched. */
function probeTradeSource(source: TradeSourceRequest): TradeSourceProbe {
  const { label, tab, missingColumns } = resolveTradeSource(source)
  const legs = totalLegs()
  const missing = missingColumns ? ['Trade', 'Side'] : []
  return {
    label,
    tab,
    columns_found: MOCK_TRADE_SOURCE_COLUMNS.filter((c) => !missing.includes(c)),
    columns_missing: missing,
    columns_absent: [],
    columns_ignored: ['Days', 'Band'],
    rows: legs,
    legs,
    rows_skipped: 0,
    trades: { open: openTrades(null).length, closed: closedTrades(null).length },
    warnings: [],
    // No `note` key at all, matching the real wire: the DTO carries
    // `skip_serializing_if = "Option::is_none"`, so a probe with nothing to
    // say omits the field rather than sending `null` (`docs/IPC.md`).
  }
}

/** `PUT /trades/source` — commit to a sheet or a CSV. */
function putTradeSource(source: TradeSourceRequest): TradeSourceResponse {
  probeTradeSource(source) // validates; throws the matching 422 for anything bad
  if (source.kind === 'manual') {
    // Unreachable: `probeTradeSource` above always throws for `manual`.
    throw new MockProblem(
      422,
      'Unprocessable Entity',
      'manual leg entry is not built yet',
      'invalid-trade-source',
    )
  }
  const { label, tab } = resolveTradeSource(source)
  mockSource = {
    kind: source.kind,
    label,
    tab,
    path: source.kind === 'csv' ? source.path : null,
    chosen_at: nowIso(),
  }
  if (source.kind === 'sheet') mockLiveSeen = true
  else mockImports.set(`csv:${tinyHash(source.path)}`, source.path)
  return tradeSourceResponse()
}

/**
 * `DELETE /trades/source` — Clear. Stops displaying the trades: the chosen
 * source is forgotten (pushed onto the front of `recent`) and the book falls
 * back to the demo book. Nothing on disk is touched — the mock never held
 * any bytes to begin with.
 */
function deleteTradeSource(): TradeSourceResponse {
  if (mockSource !== null) {
    if (mockSource.kind === 'sheet') mockLiveSeen = true
    const forgotten: RecentSource = {
      kind: mockSource.kind,
      label: mockSource.label,
      tab: mockSource.tab,
    }
    const deduped = [forgotten, ...MOCK_RECENT_SOURCES.filter((r) => r.label !== forgotten.label)]
    MOCK_RECENT_SOURCES.length = 0
    MOCK_RECENT_SOURCES.push(...deduped.slice(0, 5))
  }
  mockSource = null
  return tradeSourceResponse()
}


/* ------------------------------------------------------------------ *
 * The option chain and modeled legs
 *
 * The listing follows the server fixture's rules (`fixture.rs`), dated from
 * the browser's local today instead of the fixture clock: dailies out to 35
 * days, Friday weeklies out to 180, third-Friday SPX/AM monthlies out to two
 * years, and a quarterly on the last weekday of each quarter within a year.
 * Weekends are skipped; holidays are not, because the server's
 * `MarketCalendar` ships with an empty holiday set too.
 * ------------------------------------------------------------------ */

/** The server refuses more modeled legs (or contracts) than this, and a
 *  modeled |qty| above `MAX_MODEL_QTY`, with 422 `out-of-range`. */
const MAX_MODEL_LEGS = 64
const MAX_MODEL_QTY = 999

/** Day of week of a naive date, 0 = Sunday. */
function weekday(date: IsoDate): number {
  return new Date(`${date}T00:00:00Z`).getUTCDay()
}

function isoOf(year: number, month: number, day: number): IsoDate {
  return new Date(Date.UTC(year, month, day)).toISOString().slice(0, 10)
}

/** The third Friday of `month` (0-based). */
function thirdFriday(year: number, month: number): IsoDate {
  const first = new Date(Date.UTC(year, month, 1)).getUTCDay()
  return isoOf(year, month, 1 + ((5 - first + 7) % 7) + 14)
}

/** The third Friday of `date`'s own month. */
function thirdFridayOf(date: IsoDate): IsoDate {
  return thirdFriday(Number(date.slice(0, 4)), Number(date.slice(5, 7)) - 1)
}

/** The last Monday-to-Friday day of `month` (0-based). */
function lastWeekday(year: number, month: number): IsoDate {
  let date = isoOf(year, month + 1, 0)
  while (weekday(date) === 0 || weekday(date) === 6) date = addDays(date, -1)
  return date
}

/** Every listed expiration as of `today`, sorted by expiry then root. */
export function mockExpirations(today: IsoDate = MOCK_TODAY, product = 'SPX'): ChainExpiry[] {
  if (product === 'XSP') return xspExpirations(today)
  if (product === 'ACME') return acmeExpirations(today)
  const listed = new Map<string, ChainExpiry>()
  const add = (expiry: IsoDate, root: string, kind: ChainExpiry['kind']): void => {
    const key = `${expiry}|${root}`
    // First rule wins: a quarterly that falls on a listed weekly stays weekly.
    if (listed.has(key)) return
    listed.set(key, {
      expiry,
      dte: daysBetween(today, expiry),
      root,
      settlement: root === 'SPX' ? 'am' : 'pm',
      kind,
    })
  }

  for (let offset = 0; offset <= 180; offset += 1) {
    const date = addDays(today, offset)
    const dow = weekday(date)
    if (dow === 0 || dow === 6) continue
    if (offset <= 35) add(date, 'SPXW', dow === 5 ? 'weekly' : 'daily')
    else if (dow === 5) add(date, 'SPXW', 'weekly')
  }

  const start = new Date(`${today}T00:00:00Z`)
  for (let m = 0; m <= 25; m += 1) {
    const year = start.getUTCFullYear() + Math.floor((start.getUTCMonth() + m) / 12)
    const month = (start.getUTCMonth() + m) % 12
    const monthly = thirdFriday(year, month)
    const dte = daysBetween(today, monthly)
    if (dte >= 0 && dte <= 730) add(monthly, 'SPX', 'monthly')
    if (month % 3 === 2) {
      const quarter = lastWeekday(year, month)
      const qdte = daysBetween(today, quarter)
      if (qdte >= 0 && qdte <= 365) add(quarter, 'SPXW', 'quarterly')
    }
  }

  return [...listed.values()].sort((a, b) =>
    a.expiry === b.expiry ? a.root.localeCompare(b.root) : a.expiry.localeCompare(b.expiry),
  )
}

/** XSP's listing: every SPX date once, PM-settled under its own root, the
 *  third Friday a monthly. */
function xspExpirations(today: IsoDate): ChainExpiry[] {
  const byDate = new Map<IsoDate, ChainExpiry>()
  for (const e of mockExpirations(today)) {
    const kind = e.expiry === thirdFridayOf(e.expiry) ? 'monthly' : e.kind
    byDate.set(e.expiry, { ...e, root: 'XSP', settlement: 'pm', kind })
  }
  return [...byDate.values()].sort((a, b) => a.expiry.localeCompare(b.expiry))
}

/** A stock's listing: every Friday to 56 days, third Fridays to two years. */
function acmeExpirations(today: IsoDate): ChainExpiry[] {
  return xspExpirations(today)
    .filter((e) => weekday(e.expiry) === 5 && (e.kind === 'monthly' || e.dte <= 56))
    .map((e) => ({ ...e, root: 'ACME', kind: e.kind === 'monthly' ? 'monthly' : 'weekly' }))
}

function grid(step: number, lo: number, hi: number): number[] {
  const out: number[] = []
  for (let k = Math.ceil(lo / step) * step; k <= hi; k += step) out.push(k)
  return out
}

/**
 * The strikes listed for an expiry `dte` days out: the 25-point grid over
 * [0.75·S, 1.15·S], densified to 5 points within ±2.5 % for 21 days and less,
 * or to 10 points within ±5 % out to 60. Built off the session's opening
 * spot, not the drifting tape, so a section's rows do not reshuffle while it
 * is on screen. Every leg of the mock book sits on the 25-point grid.
 */
export function mockStrikes(dte: number): number[] {
  const s = BASE_SPOT
  const strikes = new Set(grid(25, 0.75 * s, 1.15 * s))
  if (dte <= 21) for (const k of grid(5, 0.975 * s, 1.025 * s)) strikes.add(k)
  else if (dte <= 60) for (const k of grid(10, 0.95 * s, 1.05 * s)) strikes.add(k)
  return [...strikes].sort((a, b) => a - b)
}

/** The strikes of XSP's own chain: 5 points over [0.75·S, 1.15·S], 1 point
 *  within ±5 % out to 60 days. */
function xspStrikes(dte: number): number[] {
  const s = XSP_LEVEL
  const strikes = new Set(grid(5, 0.75 * s, 1.15 * s))
  if (dte <= 60) for (const k of grid(1, 0.95 * s, 1.05 * s)) strikes.add(k)
  return [...strikes].sort((a, b) => a - b)
}

/** The stock's: 2.5 apart over [0.65·S, 1.35·S], 1 apart within ±10 % out to
 *  60 days. */
function acmeStrikes(dte: number): number[] {
  const s = ACME_SPOT
  const strikes = new Set(grid(2.5, 0.65 * s, 1.35 * s))
  if (dte <= 60) for (const k of grid(1, 0.9 * s, 1.1 * s)) strikes.add(k)
  return [...strikes].sort((a, b) => a - b)
}

/** Below a twentieth of a cent of model value there is nothing to quote. */
const UNPRICEABLE = 0.005

function chainQuote(
  listing: ChainExpiry,
  strike: number,
  right: Right,
  today: IsoDate,
  asOf: string,
  product = 'SPX',
): ChainQuote {
  const spec: LegSpec = { expiry: listing.expiry, strike, right, qty: 1, underlying: product }
  const theo = legMarkNow(spec, today)
  const t = yearFraction(today, listing.expiry)
  const iv = t > 0 ? legIv(spec, t) : null
  // XSP's model value is a tenth of an SPX one, so its floor is too.
  const priced = theo >= (product === 'XSP' ? UNPRICEABLE / XSP_DIVISOR : UNPRICEABLE)
  const sides = priced ? quoteSides(theo, spec) : null
  // Greeks in the option's own points: at its own strike, on its own spot.
  const own = product === 'XSP' ? spot / XSP_DIVISOR : axisSpot(product)
  // Only XSP's own chain carries a tape here, as the fixture's.
  const tape = product === 'XSP' ? Math.round(strike * 7 + listing.dte * 13) : null
  return {
    contract: contract(listing.expiry, strike, right, listing.root, listing.settlement, product),
    bid: sides?.bid ?? null,
    ask: sides?.ask ?? null,
    // A contract worth nothing has no mark — the Model tab shows "—" and will
    // not model it, which is the path a real far-wing quote takes too.
    mark: priced ? round2(theo) : null,
    last: null,
    iv: priced ? iv : null,
    iv_hint: null,
    greeks:
      priced && iv !== null
        ? bsmGreeks({ spot: own, strike, t, vol: iv, rate: RATE, divYield: divYieldOf(spec), right })
        : null,
    volume: tape === null ? null : tape % 997,
    open_interest: tape === null ? null : (tape % 89) * 100,
    quote_as_of: asOf,
    greeks_source: priced && iv !== null ? greeksSourceNow() : null,
  }
}

function mockChainExpirations(product: string): ChainExpirationsResponse {
  checkChainProduct(product)
  const fallback = product === 'XSP' && !mockXspOwn
  const degraded = mockGreeksMode === 'thetadata' ? [] : [DEGRADED[0] ?? '']
  if (fallback) degraded.push(`XSP chain built from SPXW ÷ 10 (${quoteSourceName()}: no XSP listing)`)
  return {
    as_of: nowIso(),
    source: quoteSourceName(),
    underlying: product,
    stale: false,
    degraded,
    expirations: mockExpirations(MOCK_TODAY, product),
  }
}

function checkChainProduct(product: string): void {
  const products = productsOf(mockGroup)
  if (!products.includes(product)) {
    throw badRequest(`a chain must be on ${products.join(' or ')}, not ${product}`)
  }
}

/**
 * An SPX chain as the XSP chain it stands for — the mock's twin of the Rust
 * `OptionChain::as_product` + `whole_strikes_only`: strikes, spot and forward
 * ÷ 10, every price ÷ 10, the vol as is, volume and open interest dropped
 * (they are SPX's), and greeks in the option's own terms (delta same, gamma ×
 * 10, theta ÷ 10, vega ÷ 10). XSP is always PM-settled and its root is `XSP`.
 * XSP lists whole-dollar strikes only, so a fractional row (SPX 7745 → 774.5)
 * is dropped unless `keep` names its XSP strike (one the book holds).
 */
export function xspView(
  chain: OptionChainResponse,
  keep: (strike: number) => boolean = () => false,
): OptionChainResponse {
  const tenth = (v: number | null): number | null => (v === null ? null : v / XSP_DIVISOR)
  const quote = (q: ChainQuote | null, strike: number): ChainQuote | null =>
    q === null
      ? null
      : {
          ...q,
          contract: contract(q.contract.expiry, strike, q.contract.right, 'XSP', 'pm', 'XSP'),
          bid: tenth(q.bid),
          ask: tenth(q.ask),
          mark: tenth(q.mark),
          last: tenth(q.last),
          greeks:
            q.greeks === null
              ? null
              : {
                  delta: q.greeks.delta,
                  gamma: q.greeks.gamma * XSP_DIVISOR,
                  theta: q.greeks.theta / XSP_DIVISOR,
                  vega: q.greeks.vega / XSP_DIVISOR,
                },
          volume: null,
          open_interest: null,
        }
  return {
    ...chain,
    underlying: 'XSP',
    spot: chain.spot / XSP_DIVISOR,
    forward: chain.forward / XSP_DIVISOR,
    root: 'XSP',
    settlement: 'pm',
    rows: chain.rows.flatMap((row) => {
      const strike = row.strike / XSP_DIVISOR
      if (!Number.isInteger(strike) && !keep(strike)) return []
      return [{ strike, call: quote(row.call, strike), put: quote(row.put, strike) }]
    }),
  }
}

export function mockOptionChain(req: OptionChainRequest): OptionChainResponse {
  // Absent means the active group's base.
  const product = req?.underlying ?? mockGroup
  checkChainProduct(product)
  if (typeof req?.expiry !== 'string' || typeof req?.root !== 'string') {
    throw new MockProblem(400, 'Bad Request', 'an option chain request needs an expiry and a root', 'bad-request')
  }
  let root = req.root
  if (product === 'XSP') {
    if (root === 'SPX') {
      throw badRequest(
        `XSP options settle pm, and SPX ${String(req.expiry)} is an AM-settled SPX expiration; ask for SPXW`,
      )
    }
    // `SPXW` stays accepted as an alias of XSP's root.
    if (root === 'SPXW') root = 'XSP'
    if (!mockXspOwn) return fallbackXspChain({ ...req, root: 'SPXW' })
  }
  return chainOn(product, { ...req, root })
}

/** The SPXW chain of the date, as XSP: what is served with no XSP quotes. */
function fallbackXspChain(req: OptionChainRequest): OptionChainResponse {
  const held = new Set(
    TRADE_SPECS.filter((s) => s.status === 'open')
      .flatMap((s) => s.legs)
      .filter((l) => l.underlying === 'XSP' && l.expiry === req.expiry)
      .map((l) => l.strike),
  )
  const chain = xspView(chainOn('SPX', req), (strike) => held.has(strike))
  return {
    ...chain,
    priced_from: 'SPXW',
    degraded: [...chain.degraded, `XSP chain built from SPXW ÷ 10 (${quoteSourceName()}: no XSP quotes)`],
  }
}

function chainOn(product: string, req: OptionChainRequest): OptionChainResponse {
  const today = MOCK_TODAY
  const listing = mockExpirations(today, product).find((e) => e.expiry === req.expiry && e.root === req.root)
  if (!listing) {
    throw new MockProblem(
      404,
      'Not Found',
      `${req.root} ${req.expiry} is not a listed expiration`,
      'not-found',
    )
  }
  const asOf = nowIso()
  const t = yearFraction(today, listing.expiry)
  const level = productSpot(product)
  const strikes =
    product === 'XSP' ? xspStrikes(listing.dte) : product === 'ACME' ? acmeStrikes(listing.dte) : mockStrikes(listing.dte)
  return {
    as_of: asOf,
    source: quoteSourceName(),
    stale: false,
    degraded: mockGreeksMode === 'thetadata' ? [] : [DEGRADED[0] ?? ''],
    underlying: product,
    spot: level,
    expiry: listing.expiry,
    root: listing.root,
    settlement: listing.settlement,
    dte: listing.dte,
    forward: round2(
      (product === 'XSP' ? spot / XSP_DIVISOR : level) *
        Math.exp((RATE - divYieldOf({ underlying: product })) * t),
    ),
    rows: strikes.map((strike) => ({
      strike,
      call: chainQuote(listing, strike, 'call', today, asOf, product),
      put: chainQuote(listing, strike, 'put', today, asOf, product),
    })),
    warnings: [],
    greeks_source: greeksSourceNow(),
  }
}

function outOfRange(detail: string): MockProblem {
  return new MockProblem(422, 'Unprocessable Entity', detail, 'out-of-range')
}

function badRequest(detail: string): MockProblem {
  return new MockProblem(400, 'Bad Request', detail, 'bad-request')
}

function checkModelProduct(underlying: string): void {
  const products = productsOf(mockGroup)
  if (!products.includes(underlying)) {
    throw badRequest(`a modeled contract must be on ${products.join(' or ')}, not ${String(underlying)}`)
  }
}

function modelKey(c: ModelContract): string {
  return `${c.underlying}|${c.root}|${c.expiry}|${c.right}|${c.strike}`
}

function wholeUnits(underlying: string, qty: number): void {
  if (!Number.isInteger(qty) || qty === 0 || Math.abs(qty) > MAX_MODEL_UNITS) {
    throw outOfRange(
      `a modeled quantity of ${qty} is not a whole number of ${unitNoun(underlying, 2)} between 1 and ${MAX_MODEL_UNITS} either way`,
    )
  }
}

/** A request's units, checked, summed per product and zero totals dropped,
 *  sorted by product. */
function netUnits<T extends { underlying: string; qty: number; price?: number | null }>(
  units: T[] | undefined,
): { underlying: string; qty: number; price: number | null }[] {
  if (!Array.isArray(units) || units.length === 0) return []
  if (units.length > MAX_MODEL_LEGS) {
    throw outOfRange(`${units.length} modeled units is more than the ${MAX_MODEL_LEGS} a model holds`)
  }
  const merged = new Map<string, { underlying: string; qty: number; price: number | null }>()
  for (const unit of units) {
    const products = productsOf(mockGroup)
    if (!products.includes(unit.underlying)) {
      throw badRequest(`a modeled unit must be on ${products.join(' or ')}, not ${String(unit.underlying)}`)
    }
    wholeUnits(unit.underlying, unit.qty)
    const price = unit.price ?? null
    const prev = merged.get(unit.underlying)
    if (prev && prev.price !== price) throw invalidCommit('two different prices were given for one contract')
    merged.set(unit.underlying, { underlying: unit.underlying, qty: (prev?.qty ?? 0) + unit.qty, price })
  }
  return [...merged.values()]
    .filter((unit) => unit.qty !== 0)
    .sort((a, b) => a.underlying.localeCompare(b.underlying))
}

/**
 * The model position a request's `model_legs` and `model_units` describe — or
 * null when they net to nothing. Same contract summed, zero totals dropped, and every leg entered
 * at today's model mark (unrounded, like the book's value), so its T+0 P&L at
 * spot is exactly zero: the server's "entry = current mark" rule.
 */
function modelSpecFrom(
  modelLegs: ModelLegDto[] | undefined,
  modelUnits?: ModelUnit[],
): TradeSpec | null {
  const legs = Array.isArray(modelLegs) ? modelLegs : []
  const units: UnitSpec[] = netUnits(modelUnits).map((u) => ({
    underlying: u.underlying,
    qty: u.qty,
    avgCost: unitLevelNow(u.underlying),
  }))
  if (legs.length === 0 && units.length === 0) return null
  if (legs.length > MAX_MODEL_LEGS) throw outOfRange(`at most ${MAX_MODEL_LEGS} model legs`)
  const merged = new Map<string, { contract: ModelContract; qty: number }>()
  for (const leg of legs) {
    checkModelProduct(leg.contract.underlying)
    if (!Number.isInteger(leg.qty) || leg.qty === 0 || Math.abs(leg.qty) > MAX_MODEL_QTY) {
      throw outOfRange(`a model leg's qty must be a non-zero integer of at most ${MAX_MODEL_QTY}`)
    }
    const key = modelKey(leg.contract)
    const previous = merged.get(key)
    merged.set(key, { contract: leg.contract, qty: (previous?.qty ?? 0) + leg.qty })
  }
  const today = MOCK_TODAY
  const specs: LegSpec[] = []
  for (const { contract: c, qty } of merged.values()) {
    if (qty === 0) continue
    const base: LegSpec = {
      expiry: c.expiry,
      strike: c.strike,
      right: c.right,
      qty,
      root: c.root,
      settlement: c.settlement,
      underlying: c.underlying,
    }
    specs.push({ ...base, avgCost: legMarkNow(base, today) })
  }
  if (specs.length === 0 && units.length === 0) return null
  return {
    units,
    id: 'model',
    name: 'Model',
    status: 'open',
    opened_on: today,
    structure: 'model',
    spotAtOpen: axisSpot(mockGroup),
    staleness: 0,
    legs: specs,
    realized: 0,
    fees: 0,
  }
}

function setModelContracts(req: SetModelContractsRequest): SetModelContractsResponse {
  const contracts = Array.isArray(req?.contracts) ? req.contracts : []
  if (contracts.length > MAX_MODEL_LEGS) throw outOfRange(`at most ${MAX_MODEL_LEGS} model contracts`)
  for (const c of contracts) checkModelProduct(c.underlying)
  const distinct = new Set(contracts.map(modelKey)).size
  // The mock prices every contract it is asked about, so nothing is missing.
  return { contracts: distinct, quoted: distinct, missing: [], refreshed: true, detail: null }
}

/** `POST /portfolio`: the trades' stats plus the model position's, whose P&L
 *  is zero by construction and whose greeks are the model's own. */
function mockPortfolio(req: PortfolioRequest): PortfolioStats {
  checkGroupIds(req?.ids ?? [])
  const wanted = new Set(req?.ids ?? [])
  const trades = [...openTrades(), ...closedTrades()].filter((t) => wanted.has(t.id))
  const model = modelSpecFrom(req?.model_legs, req?.model_units)
  if (model === null) return portfolioOf(trades)
  const stats = portfolioOf([...trades, buildTrade(model, MOCK_TODAY, nowIso())])
  // `count` is the number of trades; the model is not one.
  return { ...stats, count: trades.length }
}

/** `SPX 100 (Weeklys) 16 OCT 26 [AM] 7500 PUT` — one contract the way a TOS
 *  order line spells it (the `(Weeklys)` tag is the order's, the `[AM]` the
 *  expiry's). */
function tosContractText(c: LegSpec): string {
  const underlying = c.underlying ?? 'SPX'
  const root = c.root ?? underlying
  // TOS labels an XSP expiration "Weeklys" unless it is the month's third
  // Friday; XSP is always PM, so it never carries `[AM]`. A display
  // convention of the order string only — settlement never comes from the
  // calendar.
  // XSP and every stock list one PM root: `Weeklys` off the third Friday.
  const singleRoot = underlying === 'XSP' || !isIndexSymbol(underlying)
  const weeklys =
    singleRoot
      ? c.expiry === thirdFridayOf(c.expiry)
        ? ''
        : ' (Weeklys)'
      : root === `${underlying}W`
        ? ' (Weeklys)'
        : ''
  const am = singleRoot ? '' : (c.settlement ?? 'am') === 'am' ? ' [AM]' : ''
  const strike = String(Number(c.strike.toFixed(2)))
  return `${underlying} ${MULT}${weeklys} ${formatExpiry(c.expiry)}${am} ${strike} ${c.right.toUpperCase()}`
}

/**
 * `POST /model/orders` — **a deliberate simplification.** The server groups
 * the netted legs into the spreads TOS names (iron condors, butterflies,
 * verticals, …) and snaps single-leg prices to the SPX tick; that grammar
 * lives in Rust (`wingspan_core::tos_format`) and is not re-implemented here.
 * The mock writes one single-leg order per netted leg, limit at its own mark
 * to the cent, so every screen that lists orders has lines to show and copy.
 */
function mockModelOrders(req: ModelOrdersRequest): ModelOrdersResponse {
  const model = modelSpecFrom(req?.model_legs, req?.model_units)
  if (model === null) return { orders: [], text: '' }
  const orders: TosOrderDto[] = model.legs.map((leg) => {
    const buy = leg.qty > 0
    const n = Math.abs(leg.qty)
    const price = round2(leg.avgCost ?? 0)
    return {
      strategy: 'single',
      side: buy ? 'buy' : 'sell',
      qty: n,
      line: `${buy ? 'BUY +' : 'SELL -'}${n} ${tosContractText(leg)} @${price.toFixed(2)} LMT`,
      net_price: price,
      legs: [
        {
          contract: contract(leg.expiry, leg.strike, leg.right, leg.root, leg.settlement, leg.underlying),
          qty: leg.qty,
        },
      ],
      unquoted: [],
    }
  })
  const stockOrders: StockOrderDto[] = []
  const notes: string[] = []
  for (const unit of unitsOf(model)) {
    const signed = `${unit.qty > 0 ? '+' : '-'}${Math.abs(unit.qty)}`
    if (isIndexSymbol(unit.underlying)) {
      notes.push(
        `${unit.underlying} units are not tradable: no order line for ${signed} ${unit.underlying}.`,
      )
      continue
    }
    const price = round2(unit.avgCost ?? 0)
    const side = unit.qty > 0 ? 'buy' : 'sell'
    stockOrders.push({
      side,
      qty: Math.abs(unit.qty),
      symbol: unit.underlying,
      price,
      line: `${side.toUpperCase()} ${signed} ${unit.underlying} @${price.toFixed(2)} LMT`,
    })
  }
  return {
    orders,
    ...(stockOrders.length > 0 ? { stock_orders: stockOrders } : {}),
    ...(notes.length > 0 ? { notes } : {}),
    text: [...orders, ...stockOrders].map((order) => `${order.line}\n`).join(''),
  }
}

/* ------------------------------------------------------------------ *
 * Accounts and commit (0.6.0)
 *
 * An in-memory stand-in for the account registry. A model account carries
 * its own little book (open quantity per contract per trade) so a commit
 * visibly changes `trade_source`'s counts and a second commit can close
 * what the first opened. The demo trades behind `/trades` are not part of
 * any model account's book: a mock limitation, not a contract fact.
 * ------------------------------------------------------------------ */

const MOCK_DEFAULT_FEES: AccountFees = { ...BUILTIN_FEES }
const MAX_ACCOUNTS = 64

interface MockCommitRow {
  key: string
  underlying: string
  /** Signed open quantity (long positive). */
  qty: number
}

interface MockBookTrade {
  id: string
  name: string
  rows: MockCommitRow[]
}

interface MockModelAccount {
  id: string
  name: string
  created_at: string
  fees: AccountFees
  book: MockBookTrade[]
}

const mockModels: MockModelAccount[] = []
/** Imported CSVs seen so far, by account id (the id never reveals the path). */
const mockImports = new Map<string, string>()
let mockLiveSeen = false

function resetMockAccounts(): void {
  mockModels.length = 0
  mockImports.clear()
  mockLiveSeen = false
}

function tinyHash(text: string): string {
  let h = 0x811c9dc5
  let out = ''
  for (let round = 0; round < 2; round++) {
    for (let i = 0; i < text.length; i++) h = Math.imul(h ^ text.charCodeAt(i), 0x01000193) >>> 0
    out += h.toString(16).padStart(8, '0')
    h = Math.imul(h, 31) >>> 0
  }
  return out.slice(0, 12)
}

const MOCK_LIVE_ID = `sheet:${tinyHash(MOCK_SHEET_LABEL)}`

function invalidAccountName(detail: string): MockProblem {
  return new MockProblem(422, 'Unprocessable Entity', detail, 'invalid-account-name')
}

function slugFor(name: string): string {
  const slug = name
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+|-+$/g, '')
  if (slug.length <= 48) return slug
  const cut = slug.slice(0, 48)
  const dash = cut.lastIndexOf('-')
  return (dash > 0 ? cut.slice(0, dash) : cut).replace(/-+$/, '')
}

function checkAccountName(raw: unknown): string {
  const name = typeof raw === 'string' ? raw.trim() : ''
  // eslint-disable-next-line no-control-regex
  if (name.length < 1 || name.length > 64 || /[\u0000-\u001f\u007f]/.test(name)) {
    throw invalidAccountName('an account name must be 1–64 characters with no control characters')
  }
  return name
}

function checkFee(value: unknown, fallback: number): number {
  if (value === undefined || value === null) return fallback
  if (
    typeof value !== 'number' ||
    !Number.isFinite(value) ||
    value < 0 ||
    value > 100 ||
    Math.abs(value * 100 - Math.round(value * 100)) > 1e-6
  ) {
    throw outOfRange('a fee must be between 0 and 100 dollars with at most 2 decimals')
  }
  return value
}

/** The per-share fee: 0–1 dollar, at most 4 decimals. */
function checkShareFee(value: unknown, fallback: number): number {
  if (value === undefined || value === null) return fallback
  if (
    typeof value !== 'number' ||
    !Number.isFinite(value) ||
    value < 0 ||
    value > 1 ||
    Math.abs(value * 10000 - Math.round(value * 10000)) > 1e-6
  ) {
    throw outOfRange('a per-share fee must be between 0 and 1 dollar with at most 4 decimals')
  }
  return value
}

function modelPath(slug: string): string {
  return `${MOCK_STATE_DIR}/accounts/${slug}.csv`
}

function activeModel(): MockModelAccount | null {
  const id = mockSource?.accountId
  return id ? (mockModels.find((m) => m.id === id) ?? null) : null
}

function accountRow(m: MockModelAccount): Account {
  return {
    id: m.id,
    kind: 'model',
    name: m.name,
    label: `accounts/${m.id}.csv`,
    tab: null,
    active: activeModel()?.id === m.id,
    writable: true,
    fees: { ...m.fees },
    created_at: m.created_at,
  }
}

function activeAccount(): TradeSourceAccount | null {
  if (mockSource === null) return null
  const model = activeModel()
  if (model) return { id: model.id, name: model.name, kind: 'model', writable: true }
  if (mockSource.kind === 'sheet') {
    return { id: MOCK_LIVE_ID, name: mockSource.label, kind: 'live', writable: false }
  }
  const path = mockSource.path ?? mockSource.label
  const id = `csv:${tinyHash(path)}`
  return { id, name: path.split('/').pop() ?? path, kind: 'import', writable: false }
}

function accountsResponse(): AccountsResponse {
  const active = activeAccount()
  const accounts: Account[] = []
  if (mockLiveSeen || active?.kind === 'live') {
    accounts.push({
      id: MOCK_LIVE_ID,
      kind: 'live',
      name: MOCK_SHEET_LABEL,
      label: MOCK_SHEET_LABEL,
      tab: 'Legs',
      active: active?.id === MOCK_LIVE_ID,
      writable: false,
      fees: null,
      created_at: null,
    })
  }
  const models = [...mockModels].sort((a, b) =>
    a.name.toLowerCase().localeCompare(b.name.toLowerCase()),
  )
  for (const m of models) accounts.push(accountRow(m))
  for (const [id, path] of mockImports) {
    accounts.push({
      id,
      kind: 'import',
      name: path.split('/').pop() ?? path,
      label: path,
      tab: null,
      active: active?.id === id,
      writable: false,
      fees: null,
      created_at: null,
    })
  }
  return { accounts, active_id: active?.id ?? null, default_fees: { ...MOCK_DEFAULT_FEES } }
}

/** Counts a model account's book: a trade is open while any row is. */
function bookCounts(m: MockModelAccount): { open: number; closed: number; legs: number } {
  let open = 0
  let closed = 0
  let legs = 0
  for (const t of m.book) {
    const live = t.rows.filter((r) => r.qty !== 0)
    legs += t.rows.length
    if (live.length > 0) open++
    else closed++
  }
  return { open, closed, legs }
}

function selectAccount(id: unknown): TradeSourceResponse {
  const list = accountsResponse().accounts
  const found = list.find((a) => a.id === id)
  if (!found) throw new MockProblem(404, 'Not Found', 'no such account', 'not-found')
  if (found.active) return tradeSourceResponse()
  if (found.kind === 'model') {
    mockSource = {
      kind: 'csv',
      label: modelPath(found.id),
      tab: null,
      path: modelPath(found.id),
      chosen_at: nowIso(),
      accountId: found.id,
    }
  } else if (found.kind === 'live') {
    mockSource = { kind: 'sheet', label: MOCK_SHEET_LABEL, tab: 'Legs', path: null, chosen_at: nowIso() }
  } else {
    const path = mockImports.get(found.id) ?? found.label
    mockSource = { kind: 'csv', label: path, tab: null, path, chosen_at: nowIso() }
  }
  return tradeSourceResponse()
}

function createAccount(req: Record<string, unknown>): CreateAccountResponse {
  const name = checkAccountName(req.name)
  const slug = slugFor(name)
  if (slug === '') throw invalidAccountName('that name has no letters or digits to build a file name from')
  if (mockModels.some((m) => m.id === slug)) {
    throw invalidAccountName(`an account file called ${slug}.csv already exists`)
  }
  if (mockModels.length >= MAX_ACCOUNTS) throw outOfRange(`at most ${MAX_ACCOUNTS} model accounts`)
  const fees: AccountFees = {
    fee_per_contract: checkFee(req.fee_per_contract, MOCK_DEFAULT_FEES.fee_per_contract),
    fee_per_contract_xsp: checkFee(req.fee_per_contract_xsp, MOCK_DEFAULT_FEES.fee_per_contract_xsp),
    fee_per_contract_other: checkFee(req.fee_per_contract_other, BUILTIN_FEES.fee_per_contract_other),
    fee_per_share: checkShareFee(req.fee_per_share, 0),
  }
  const account: MockModelAccount = { id: slug, name, created_at: nowIso(), fees, book: [] }
  mockModels.push(account)
  const trade_source = req.select === false ? null : selectAccount(slug)
  return { account: accountRow(account), trade_source }
}

function updateAccount(req: Record<string, unknown>): Account {
  const found = mockModels.find((m) => m.id === req.id)
  if (!found) {
    if (accountsResponse().accounts.some((a) => a.id === req.id)) {
      throw new MockProblem(422, 'Unprocessable Entity', 'only a model account can be edited', 'account-read-only')
    }
    throw new MockProblem(404, 'Not Found', 'no such account', 'not-found')
  }
  if (req.name !== undefined) {
    const name = checkAccountName(req.name)
    if (mockModels.some((m) => m !== found && m.name.toLowerCase() === name.toLowerCase())) {
      throw invalidAccountName('another account already has that name')
    }
    found.name = name
  }
  found.fees = {
    fee_per_contract: checkFee(req.fee_per_contract, found.fees.fee_per_contract),
    fee_per_contract_xsp: checkFee(req.fee_per_contract_xsp, found.fees.fee_per_contract_xsp),
    fee_per_contract_other: checkFee(
      req.fee_per_contract_other,
      found.fees.fee_per_contract_other ?? BUILTIN_FEES.fee_per_contract_other,
    ),
    fee_per_share: checkShareFee(req.fee_per_share, found.fees.fee_per_share ?? 0),
  }
  return accountRow(found)
}

/**
 * `DELETE /accounts/{id}` — removes a model account. Refused exactly as
 * `updateAccount` refuses a non-model or unknown id. The account leaves the
 * registry and the recent list; if it was the active one the book falls
 * back as Clear's does (to the demo book, in the mock) — never to another
 * account — but it is not pushed onto `recent`: there is nothing left to
 * go back to.
 */
function deleteAccount(id: string): DeleteAccountResponse {
  const found = mockModels.find((m) => m.id === id)
  if (!found) {
    if (accountsResponse().accounts.some((a) => a.id === id)) {
      throw new MockProblem(422, 'Unprocessable Entity', 'only a model account can be deleted', 'account-read-only')
    }
    throw new MockProblem(404, 'Not Found', 'no such account', 'not-found')
  }
  const wasActive = activeModel() === found
  mockModels.splice(mockModels.indexOf(found), 1)
  const path = modelPath(found.id)
  const kept = MOCK_RECENT_SOURCES.filter((r) => r.label !== path)
  MOCK_RECENT_SOURCES.length = 0
  MOCK_RECENT_SOURCES.push(...kept)
  if (wasActive) mockSource = null
  return { deleted: { id: found.id, name: found.name }, trade_source: tradeSourceResponse() }
}

/**
 * Test seam: puts a trade straight into a model account's book — the only
 * way a mock account can hold a contract that has already expired, since
 * a commit refuses to open one.
 */
export function seedMockAccountTrade(
  accountId: string,
  trade: {
    id: string
    name: string
    legs: { contract: ModelContract; qty: number }[]
    units?: ModelUnit[]
  },
): void {
  const account = mockModels.find((m) => m.id === accountId)
  if (!account) throw new Error(`mock: no model account ${accountId}`)
  account.book.push({
    id: trade.id,
    name: trade.name,
    rows: [
      ...trade.legs.map((leg) => ({ key: modelKey(leg.contract), underlying: leg.contract.underlying, qty: leg.qty })),
      ...(trade.units ?? []).map((u) => ({ key: unitKey(u.underlying), underlying: u.underlying, qty: u.qty })),
    ],
  })
}

function unitKey(underlying: string): string {
  return `units|${underlying}`
}

function invalidCommit(detail: string): MockProblem {
  return new MockProblem(422, 'Unprocessable Entity', detail, 'invalid-commit')
}

function contractOf(c: ModelContract): OptionContract {
  const root = c.root || c.underlying
  return {
    underlying: c.underlying,
    root,
    expiry: c.expiry,
    settlement: c.settlement,
    strike: c.strike,
    right: c.right,
    multiplier: c.multiplier,
    osi: `${root.padEnd(6)}${c.expiry.slice(2).replace(/-/g, '')}${c.right === 'call' ? 'C' : 'P'}${String(Math.round(c.strike * 1000)).padStart(8, '0')}`,
    tos_code: tosCode(root, c.expiry, c.right, c.strike),
  }
}

/** SPX and XSP have their own fees; everything else the third. */
function commitFee(fees: AccountFees, underlying: string): number {
  if (underlying === 'XSP') return fees.fee_per_contract_xsp
  if (underlying === 'SPX') return fees.fee_per_contract
  return fees.fee_per_contract_other ?? BUILTIN_FEES.fee_per_contract_other
}

/** No leg opens into a trade of another group. */
function checkTradeGroup(trade: MockBookTrade): void {
  const spec = TRADE_SPECS.find((s) => s.id === trade.id)
  const first = trade.rows[0]?.underlying
  const group = first !== undefined ? groupOf(first) : spec ? groupOfSpec(spec) : mockGroup
  if (group !== mockGroup) {
    throw invalidCommit(
      `"${trade.name}" is an ${group} trade; give the ${mockGroup} legs a new trade name`,
    )
  }
}

/** `POST /model/commit` — plans (and unless `dry_run`, applies) a commit. */
function commitModel(req: CommitModelRequest): CommitModelResponse {
  const account = activeModel()
  if (account === null) {
    throw new MockProblem(
      422,
      'Unprocessable Entity',
      'Commit is for model accounts: the active account is not one',
      'account-read-only',
    )
  }
  const legs = Array.isArray(req?.legs) ? req.legs : []
  if (legs.length > MAX_MODEL_LEGS) throw outOfRange(`at most ${MAX_MODEL_LEGS} legs`)
  // Net like `model_legs`: the same contract summed, zero totals dropped.
  const merged = new Map<string, { contract: ModelContract; qty: number; price: number | null }>()
  for (const leg of legs) {
    checkModelProduct(leg.contract.underlying)
    if (!Number.isInteger(leg.qty) || leg.qty === 0 || Math.abs(leg.qty) > MAX_MODEL_QTY) {
      throw outOfRange(`a leg's qty must be a non-zero integer of at most ${MAX_MODEL_QTY}`)
    }
    if (leg.contract.multiplier !== MULT) throw invalidCommit('only multiplier-100 contracts can be committed')
    const key = modelKey(leg.contract)
    const prev = merged.get(key)
    const price = leg.price ?? null
    // As Rust: an absent price ("at the mark") beside a given one is a
    // conflict too, not a merge (docs/IPC.md §commit_model).
    if (prev && prev.price !== price) {
      throw invalidCommit('two different prices were given for one contract')
    }
    merged.set(key, { contract: leg.contract, qty: (prev?.qty ?? 0) + leg.qty, price })
  }
  const netted = [...merged.entries()].filter(([, v]) => v.qty !== 0)
  const nettedUnits = netUnits(req?.units)
  if (netted.length === 0 && nettedUnits.length === 0) throw invalidCommit('the legs net to nothing')
  for (const v of [...netted.map(([, leg]) => leg), ...nettedUnits]) {
    const p = v.price
    if (p !== null && (p < 0 || p > 100000 || Math.abs(p * 10000 - Math.round(p * 10000)) > 1e-6)) {
      throw outOfRange('a price must be between 0 and 100000 with at most 4 decimals')
    }
  }

  const ids = [...new Set(req.trade_ids ?? [])]
  if (ids.length > 64) throw outOfRange('at most 64 trades')
  const existing = ids.map((id) => {
    const inBook = account.book.find((t) => t.id === id)
    if (inBook) return inBook
    const demo = openTrades(null).find((t) => t.id === id)
    if (!demo) throw new MockProblem(404, 'Not Found', `no such trade ${id}`, 'not-found')
    // A demo trade the account's own book has not met yet: nothing to close.
    return { id: demo.id, name: demo.name, rows: [] } as MockBookTrade
  })
  const rawName = typeof req.new_trade_name === 'string' ? req.new_trade_name.trim() : ''
  if (
    rawName !== '' &&
    // eslint-disable-next-line no-control-regex
    (rawName.length > 64 || /[|\u0000-\u001f\u007f]/.test(rawName) || /^[=+\-@]/.test(rawName))
  ) {
    throw invalidCommit('that trade name cannot be written to a CSV')
  }

  // Prices: given, or the mark the model enters the leg at.
  const priced = netted.map(([key, v]) => {
    const spec: LegSpec = {
      expiry: v.contract.expiry,
      strike: v.contract.strike,
      right: v.contract.right,
      qty: v.qty,
      root: v.contract.root,
      settlement: v.contract.settlement,
      underlying: v.contract.underlying,
    }
    // An expired contract (expiry before today; one settling today is
    // live) settles: its default price is the value the book gives it —
    // intrinsic at the mock's spot, which is also what `legMark` answers
    // once there is no time left.
    const expired = v.contract.expiry < MOCK_TODAY
    const price = v.price ?? Math.round(legMarkNow(spec) * 100) / 100
    const source: CommitPriceSource = v.price !== null ? 'given' : expired ? 'settlement' : 'mark'
    return { key, v, price, source, expired }
  })

  const pricedUnits: CommitPricedUnit[] = nettedUnits.map((u) => ({
    underlying: u.underlying,
    qty: u.qty,
    price: u.price ?? round2(unitLevelNow(u.underlying)),
    price_source: u.price !== null ? 'given' : 'mark',
  }))

  // One list for the planner: legs, then units, each with its own code, fee
  // and multiplier.
  const items = [
    ...priced.map(({ key, v, price, expired }) => ({
      key,
      underlying: v.contract.underlying,
      code: contractOf(v.contract).tos_code,
      qty: v.qty,
      price,
      expired,
      expiry: v.contract.expiry,
      // An expiration is not a trade: no fee.
      fee: expired ? 0 : commitFee(account.fees, v.contract.underlying),
      multiplier: MULT,
    })),
    ...pricedUnits.map((u) => ({
      key: unitKey(u.underlying),
      underlying: u.underlying,
      code: u.underlying,
      qty: u.qty,
      price: u.price,
      expired: false,
      expiry: MOCK_TODAY,
      fee: isIndexSymbol(u.underlying) ? 0 : (account.fees.fee_per_share ?? 0),
      multiplier: 1,
    })),
  ]

  const lines: CommitLine[] = []
  const multipliers: number[] = []
  let rowsClosed = 0
  let rowsSplit = 0
  let rowsAdded = 0
  const opens: (typeof items)[number][] = []
  const closes: { trade: MockBookTrade; row: MockCommitRow; k: number }[] = []
  for (const item of items) {
    const { key, code, price, expired, fee } = item
    let left = item.qty
    for (const t of existing) {
      for (const row of t.rows) {
        if (row.key !== key || left === 0 || Math.sign(row.qty) === Math.sign(left) || row.qty === 0) continue
        const k = Math.min(Math.abs(left), Math.abs(row.qty)) * Math.sign(left)
        closes.push({ trade: t, row, k })
        if (Math.abs(k) < Math.abs(row.qty)) rowsSplit++
        rowsClosed++
        left -= k
        multipliers.push(item.multiplier)
        lines.push({
          action: 'close',
          trade_id: t.id,
          side: k > 0 ? 'buy' : 'sell',
          qty: Math.abs(k),
          tos_code: code,
          price,
          fees: round2(Math.abs(k) * fee),
          // An expired contract's close is dated the day it settled.
          date: expired ? item.expiry : MOCK_TODAY,
        })
      }
    }
    if (left !== 0 && expired) {
      throw invalidCommit(
        `${code} expired on ${item.expiry}: an expired contract can only close what the chosen trades hold open, and ${Math.abs(left)} of its ${Math.abs(item.qty)} would open a new position`,
      )
    }
    if (left !== 0) opens.push({ ...item, qty: left })
  }
  let target: CommitTrade | null = null
  let targetTrade: MockBookTrade | null = null
  if (opens.length > 0) {
    if (rawName !== '') {
      const id = `${slugFor(rawName)}-${MOCK_TODAY}`
      if (account.book.some((t) => t.id === id)) throw invalidCommit(`a trade ${id} already exists`)
      target = { id, name: rawName, new: true }
      targetTrade = { id, name: rawName, rows: [] }
    } else if (existing.length === 1 && existing[0]) {
      targetTrade = existing[0]
      checkTradeGroup(targetTrade)
      target = { id: targetTrade.id, name: targetTrade.name, new: false }
    } else {
      throw invalidCommit('name the new trade the remaining quantity opens in')
    }
    for (const o of opens) {
      rowsAdded++
      multipliers.push(o.multiplier)
      lines.push({
        action: 'open',
        trade_id: target.id,
        side: o.qty > 0 ? 'buy' : 'sell',
        qty: Math.abs(o.qty),
        tos_code: o.code,
        price: o.price,
        fees: round2(Math.abs(o.qty) * o.fee),
        date: MOCK_TODAY,
      })
    }
  }

  const fees = round2(lines.reduce((a, l) => a + l.fees, 0))
  const netCash = round2(
    lines.reduce((a, l, i) => a + (l.side === 'sell' ? 1 : -1) * l.qty * l.price * (multipliers[i] ?? MULT), 0) -
      fees,
  )

  let committed = false
  if (!req.dry_run) {
    for (const { row, k } of closes) row.qty += k
    if (targetTrade !== null) {
      if (target?.new) account.book.push(targetTrade)
      else if (!account.book.includes(targetTrade)) account.book.push(targetTrade)
      for (const o of opens) targetTrade.rows.push({ key: o.key, underlying: o.underlying, qty: o.qty })
    }
    committed = true
  }
  const counts = bookCounts(account)
  return {
    committed,
    account: { id: account.id, name: account.name },
    date: MOCK_TODAY,
    trade: target,
    legs: priced.map((p) => ({
      contract: contractOf(p.v.contract),
      qty: p.v.qty,
      price: p.price,
      price_source: p.source,
    })),
    ...(pricedUnits.length > 0 ? { units: pricedUnits } : {}),
    lines,
    rows_closed: rowsClosed,
    rows_split: rowsSplit,
    rows_added: rowsAdded,
    fees,
    net_cash: netCash,
    trades_open: counts.open,
    trades_closed: counts.closed,
  }
}

/* ------------------------------------------------------------------ *
 * Simulated event stream
 * ------------------------------------------------------------------ */

type MockEventHandler = (event: string, payload: unknown) => void

const mockListeners = new Set<MockEventHandler>()

/** Walks spot a little every few seconds so SSE wiring is visible in demo mode. */
export function startMockEvents(handler: MockEventHandler): () => void {
  const timer = setInterval(() => {
    const drift = (Math.random() - 0.5) * 3
    spot = round2(spot + drift)
    spotChange = round2(spotChange + drift)
    handler('snapshot', mockSnapshot())
  }, 5000)
  mockListeners.add(handler)
  handler('snapshot', mockSnapshot())
  return () => {
    clearInterval(timer)
    mockListeners.delete(handler)
  }
}

/* ------------------------------------------------------------------ *
 * The active underlying
 * ------------------------------------------------------------------ */

const EQUITY_NOTE = (symbol: string): string =>
  `${symbol} options are American-style. Wingspan prices them as European, so early exercise and dividends are only approximated; an expired leg is settled in cash at its intrinsic value, and assignment into stock is not modeled.`

function underlyingsResponse(): UnderlyingsResponse {
  const groups = [...new Set(['SPX', mockGroup, ...TRADE_SPECS.map(groupOfSpec)])].sort((a, b) =>
    a === 'SPX' ? -1 : b === 'SPX' ? 1 : a.localeCompare(b),
  )
  const count = (group: string, status: TradeSpec['status']): number =>
    TRADE_SPECS.filter((s) => s.status === status && groupOfSpec(s) === group).length
  return {
    active: mockGroup,
    products: productsOf(mockGroup),
    note: isIndexSymbol(mockGroup) ? null : EQUITY_NOTE(mockGroup),
    underlyings: groups.map((symbol) => ({
      symbol,
      open_trades: count(symbol, 'open'),
      closed_trades: count(symbol, 'closed'),
    })),
    recent: [...mockRecentUnderlyings],
  }
}

/** `PUT /underlyings/active`: all or nothing, then the two events. */
function setUnderlying(symbol: unknown): UnderlyingsResponse {
  const normalized = normalizeSymbol(typeof symbol === 'string' ? symbol : '')
  if (!normalized.ok) throw badRequest(normalized.error)
  const { group } = normalized
  if (group === mockGroup) return underlyingsResponse()
  if (!MOCK_GROUPS.includes(group)) {
    throw new MockProblem(
      422,
      'Unprocessable Entity',
      `No price for ${group}: the demo has prices for SPX, XSP and ACME only`,
      'underlying-unavailable',
    )
  }
  mockGroup = group
  if (group !== 'SPX') {
    const others = mockRecentUnderlyings.filter((s) => s !== group)
    mockRecentUnderlyings.length = 0
    mockRecentUnderlyings.push(group, ...others.slice(0, MAX_RECENT_UNDERLYINGS - 1))
  }
  for (const listener of mockListeners) {
    listener('trades_changed', { reason: 'underlying' })
    listener('snapshot', mockSnapshot())
  }
  return underlyingsResponse()
}

/* ------------------------------------------------------------------ *
 * Router
 * ------------------------------------------------------------------ */

export class MockNotFound extends Error {}

/** The mock has no history: the time control is shown, disabled, and live. */
export function mockTimeTravel(): TimeTravel {
  const now = nowIso()
  return {
    available: false,
    reason: 'Option data is not available for past times: no configured market-data provider has historical option prices.',
    provider: null,
    live: true,
    at: now,
    present: now,
    date: newYorkDateOf(now) ?? now.slice(0, 10),
    earliest: null,
    session: null,
    steps: {
      minus_1d: null,
      minus_1h: null,
      minus_15m: null,
      plus_15m: null,
      plus_1h: null,
      plus_1d: null,
    },
    timezone: 'America/New_York',
  }
}

function putTime(): never {
  throw new MockProblem(
    422,
    'Unprocessable Entity',
    'Option data is not available for past times: no configured market-data provider has historical option prices.',
    'history-unavailable',
  )
}

/** A mocked RFC 9457 failure — `client.ts` turns it into an `ApiError`. */
export class MockProblem extends Error {
  readonly problem: ProblemJson

  /**
   * `slug` is optional, but every trade-source throw carries one: the error
   * slugs (`sheet-not-shared`, `sheet-tab-not-found`, `invalid-trade-source`,
   * …) are asserted by `errorSlug()`, which reads the last segment of
   * `problem.type` — so a slug given here lands there as
   * `https://wingspan.invalid/problems/<slug>`.
   */
  constructor(status: number, title: string, detail: string, slug?: string) {
    super(detail)
    this.name = 'MockProblem'
    this.problem = {
      title,
      status,
      detail,
      ...(slug ? { type: `https://wingspan.invalid/problems/${slug}` } : {}),
    }
  }
}

function tradesResponse(): TradesResponse {
  const trades = openTrades()
  return {
    as_of: nowIso(),
    trades,
    portfolio_all: portfolioOf(trades),
    warning_count: allWarnings().length,
    underlying: mockGroup,
  }
}

function closedResponse(): ClosedTradesResponse {
  const trades = closedTrades()
  const wins = trades.filter((t) => t.pnl_total > 0).length
  return {
    underlying: mockGroup,
    trades,
    totals: {
      // Pre-fee, matching the server: `realized - fees === pnl_total`.
      realized: round2(trades.reduce((a, t) => a + t.realized, 0)),
      fees: round2(trades.reduce((a, t) => a + t.fees, 0)),
      pnl_total: round2(trades.reduce((a, t) => a + t.pnl_total, 0)),
      count: trades.length,
      win_rate: trades.length > 0 ? wins / trades.length : 0,
      avg_days_held:
        trades.length > 0 ? round2(trades.reduce((a, t) => a + t.dit, 0) / trades.length) : 0,
    },
  }
}

/**
 * Resolve one API call against the mock. `path` is everything after
 * `/api/v1`, including any query string.
 */
export function mockRequest(path: string, init?: RequestInit): unknown {
  const [rawPath, search = ''] = path.split('?')
  const route = (rawPath ?? '').replace(/\/+$/, '') || '/'
  const method = (init?.method ?? 'GET').toUpperCase()
  const body = init?.body ? (JSON.parse(String(init.body)) as Record<string, unknown>) : {}

  if (method === 'DELETE') {
    if (route === '/trades/source') return deleteTradeSource()
    if (route.startsWith('/accounts/')) return deleteAccount(decodeURIComponent(route.slice('/accounts/'.length)))
    throw new MockNotFound(`mock: no DELETE route for ${route}`)
  }

  if (method === 'PUT') {
    if (route === '/trades/source') return putTradeSource(body.source as TradeSourceRequest)
    if (route === '/accounts/active') return selectAccount(body.id)
    if (route === '/underlyings/active') return setUnderlying(body.symbol)
    if (route === '/time') return putTime()
    if (route === '/model/contracts') {
      return setModelContracts(body as unknown as SetModelContractsRequest)
    }
    throw new MockNotFound(`mock: no PUT route for ${route}`)
  }

  if (method === 'PATCH') {
    if (route === '/accounts') return updateAccount(body)
    throw new MockNotFound(`mock: no PATCH route for ${route}`)
  }

  if (method === 'POST') {
    switch (route) {
      case '/accounts':
        return createAccount(body)
      case '/model/commit':
        return commitModel(body as unknown as CommitModelRequest)
      case '/risk-graph':
        return mockRiskGraph(body as unknown as RiskGraphRequest)
      case '/what-if':
        return mockWhatIf(body as unknown as WhatIfRequest)
      case '/reload': {
        const reloaded: ReloadResponse = { reloaded: true, trades: openTrades(null).length }
        return reloaded
      }
      case '/trades/source/probe':
        return probeTradeSource(body.source as TradeSourceRequest)
      case '/chain':
        return mockOptionChain(body as unknown as OptionChainRequest)
      case '/portfolio':
        return mockPortfolio(body as unknown as PortfolioRequest)
      case '/model/orders':
        return mockModelOrders(body as unknown as ModelOrdersRequest)
      default:
        throw new MockNotFound(`mock: no POST route for ${route}`)
    }
  }

  // Every remaining route is a GET.
  if (method !== 'GET') {
    throw new MockNotFound(`mock: no ${method} route for ${route}`)
  }

  switch (route) {
    case '/market/snapshot':
      return mockSnapshot()
    case '/trades':
      return tradesResponse()
    case '/trades/closed':
      return closedResponse()
    case '/trades/source':
      return tradeSourceResponse()
    case '/accounts':
      return accountsResponse()
    case '/time':
      return mockTimeTravel()
    case '/underlyings':
      return underlyingsResponse()
    case '/portfolio': {
      const ids = new URLSearchParams(search).get('ids')
      const wanted = ids ? ids.split(',').filter(Boolean) : []
      checkGroupIds(wanted)
      const set = new Set(wanted)
      return portfolioOf([...openTrades(), ...closedTrades()].filter((t) => set.has(t.id)))
    }
    case '/reconciliation':
      return mockReconciliation()
    case '/warnings': {
      const warnings: WarningsResponse = { warnings: allWarnings() }
      return warnings
    }
    case '/config':
      return MOCK_CONFIG
    case '/underlying/stats':
      return mockUnderlyingStats(new URLSearchParams(search).get('underlying') ?? mockGroup)
    case '/chain/expirations':
      return mockChainExpirations(new URLSearchParams(search).get('underlying') ?? mockGroup)
    default:
      throw new MockNotFound(`mock: no route for ${route}`)
  }
}

export const MOCK_SPOT = BASE_SPOT
