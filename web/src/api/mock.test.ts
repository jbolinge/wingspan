import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { nearestPriceIndex } from '../lib/readout'
import { ApiError, apiFetch, setMockMode } from './client'
import {
  MOCK_CSV_PATH,
  MOCK_TODAY,
  MOCK_SPOT,
  mockExpirations,
  mockOptionChain,
  mockRequest,
  mockRiskGraph,
  mockStrikes,
  mockWhatIf,
  resetMockTradeSource,
  resolveGraphDates,
  resolveGraphDays,
  resetMockUnderlying,
  setMockXspOwnQuotes,
  xspView,
} from './mock'
import type {
  ChainExpirationsResponse,
  ClosedTradesResponse,
  ModelLeg,
  ModelOrdersResponse,
  PortfolioStats,
  OptionChainResponse,
  ReconciliationResponse,
  RiskGraphRequest,
  SetModelContractsResponse,
  Trade,
  TradeSourceRequest,
  TradeSourceResponse,
  TradesResponse,
  WarningsResponse,
  WhatIfRequest,
} from './types'

const trades = () => mockRequest('/trades') as TradesResponse

function baseRequest(overrides: Partial<RiskGraphRequest> = {}): RiskGraphRequest {
  return {
    trade_ids: [],
    price_range: null,
    points: 241,
    dates: null,
    vol_shift: 0,
    vol_shift_by_expiry: {},
    spot_override: null,
    include_realized: true,
    model_legs: [],
    ...overrides,
  }
}

describe('GET /trades', () => {
  it('returns open trades with the documented fields populated', () => {
    const response = trades()
    expect(response.trades.length).toBeGreaterThan(0)
    for (const trade of response.trades) {
      expect(trade.status).toBe('open')
      expect(trade.id).toMatch(/^[a-z0-9-]+$/)
      expect(Number.isFinite(trade.pnl_total)).toBe(true)
      expect(Number.isFinite(trade.greeks.delta)).toBe(true)
      expect(trade.dte).not.toBeNull()
      expect(trade.legs.length).toBeGreaterThan(0)
    }
  })

  it('keeps total P&L equal to open P&L plus realised minus fees', () => {
    for (const trade of trades().trades) {
      expect(trade.pnl_total).toBeCloseTo(trade.pnl_open + trade.realized - trade.fees, 1)
    }
  })

  it('carries the demo book’s Oct Strangle: both short legs at their fills', () => {
    const strangle = trades().trades.find((t) => t.name === 'Oct Strangle')
    expect(strangle?.id).toBe('oct-strangle-2026-08-24')
    expect(strangle?.realized).toBe(0)
    expect(strangle?.fees).toBe(2.52)
    expect(strangle?.legs).toHaveLength(2)
    expect(strangle?.legs.map((l) => l.contract.tos_code)).toEqual([
      'SPX261016C8200',
      'SPX261016P7200',
    ])
    expect(strangle?.legs.map((l) => l.avg_cost)).toEqual([56.45, 57.75])
    expect(strangle?.legs.every((l) => l.qty === -1)).toBe(true)
  })

  it('builds OSI symbols with a six-character root and thousandths strike', () => {
    const leg = trades().trades.flatMap((t) => t.legs)[0]
    expect(leg?.contract.osi).toMatch(/^.{6}\d{6}[PC]\d{8}$/)
  })

  it('aggregates the portfolio and names its weighted-vega reference', () => {
    const stats = trades().portfolio_all
    expect(stats.count).toBe(trades().trades.length)
    expect(stats.weighted_vega_reference).toBe('30d')
  })

  it('measures every row against the book reference, so the rows add up to it', () => {
    const response = trades()
    const rows = response.trades.reduce((acc, t) => acc + t.weighted_vega, 0)
    expect(rows).toBeCloseTo(response.portfolio_all.weighted_vega, 6)
  })
})

describe('GET /trades/closed', () => {
  it('reports totals, a win rate and the Aug Hedge quarantine', () => {
    const response = mockRequest('/trades/closed') as ClosedTradesResponse
    expect(response.totals.count).toBe(response.trades.length)
    expect(response.totals.win_rate).toBeGreaterThanOrEqual(0)
    expect(response.totals.win_rate).toBeLessThanOrEqual(1)
    const hedge = response.trades.find((t) => t.name === 'Aug Hedge')
    expect(hedge?.id).toBe('aug-hedge-2026-07-30')
    expect(hedge?.quarantined).toHaveLength(6)
    expect(hedge?.closed_on).toBe('2026-08-27')
    expect(hedge?.pnl_total).toBeCloseTo(-290.04, 2)
  })

  it('carries the demo book’s closed put spread: +440 on 10.08 of fees', () => {
    const response = mockRequest('/trades/closed') as ClosedTradesResponse
    const spread = response.trades.find((t) => t.name === 'Sep Put Spread')
    expect(spread?.id).toBe('sep-put-spread-2026-08-10')
    expect(spread?.realized).toBe(440)
    expect(spread?.fees).toBe(10.08)
    expect(spread?.pnl_total).toBeCloseTo(429.92, 2)
    expect(spread?.closed_on).toBe('2026-08-21')
  })
})

describe('GET /portfolio', () => {
  it('scopes the stats to the requested ids', () => {
    const all = trades()
    const one = all.trades[0] as Trade
    const stats = mockRequest(`/portfolio?ids=${one.id}`) as PortfolioStats
    expect(stats.count).toBe(1)
    expect(stats.pnl_total).toBeCloseTo(one.pnl_total, 1)
  })

  it('is empty for an empty id list', () => {
    expect((mockRequest('/portfolio?ids=') as PortfolioStats).count).toBe(0)
  })
})

describe('POST /risk-graph', () => {
  it('returns a shared x-axis, the ONE line set and the summary readouts', () => {
    const ids = trades().trades.map((t) => t.id)
    const graph = mockRiskGraph(baseRequest({ trade_ids: ids }))
    // 241 uniform samples plus spot and the in-range strikes, inserted in order.
    expect(graph.prices.length).toBeGreaterThanOrEqual(241)
    expect(graph.prices.every((p, i) => i === 0 || p > graph.prices[i - 1]!)).toBe(true)
    expect(graph.lines.some((l) => l.kind === 't0')).toBe(true)
    expect(graph.lines.some((l) => l.kind === 'expiry')).toBe(true)
    expect(graph.lines.every((l) => l.pnl.length === graph.prices.length)).toBe(true)
    expect(graph.pop).toBeGreaterThanOrEqual(0)
    expect(graph.pop).toBeLessThanOrEqual(1)
    expect(graph.max_profit_on_range).toBeGreaterThanOrEqual(graph.max_loss_on_range)
    expect(graph.sigma_bands.two[0]).toBeLessThan(graph.sigma_bands.one[0])
    expect(graph.sigma_bands.two[1]).toBeGreaterThan(graph.sigma_bands.one[1])
  })

  it('holds the documented invariant: the T+0 line at spot equals total P&L', () => {
    for (const trade of trades().trades) {
      const graph = mockRiskGraph(
        baseRequest({
          trade_ids: [trade.id],
          price_range: { min: MOCK_SPOT - 10, max: MOCK_SPOT + 10 },
          points: 21,
        }),
      )
      const index = nearestPriceIndex(graph.prices, graph.spot)
      const t0 = graph.lines.find((l) => l.kind === 't0')
      expect(t0, `${trade.name} has a T+0 line`).toBeDefined()
      expect(t0?.pnl[index], trade.name).toBeCloseTo(trade.pnl_total, 0)
    }
  })

  it('drops realised P&L and fees when include_realized is false', () => {
    const trade = trades().trades.find((t) => t.realized !== 0) as Trade
    const graph = mockRiskGraph(
      baseRequest({
        trade_ids: [trade.id],
        price_range: { min: MOCK_SPOT - 10, max: MOCK_SPOT + 10 },
        points: 21,
        include_realized: false,
      }),
    )
    const index = nearestPriceIndex(graph.prices, graph.spot)
    expect(graph.lines.find((l) => l.kind === 't0')?.pnl[index]).toBeCloseTo(trade.pnl_open, 0)
  })

  it('honours an absolute price range and the point count', () => {
    const ids = [trades().trades[0]!.id]
    const graph = mockRiskGraph(
      baseRequest({ trade_ids: ids, price_range: { min: 6000, max: 8000 }, points: 101 }),
    )
    expect(graph.prices[0]).toBe(6000)
    expect(graph.prices.at(-1)).toBe(8000)
    // The 101 uniform samples, plus spot and any strike that falls between them.
    expect(graph.prices.length).toBeGreaterThanOrEqual(101)
    expect(graph.prices).toContain(graph.spot)
  })

  it('centres a percentage range on the spot override without moving the tape', () => {
    const ids = [trades().trades[0]!.id]
    const graph = mockRiskGraph(
      baseRequest({ trade_ids: ids, price_range: { pct: 0.1 }, spot_override: 7000 }),
    )
    expect(graph.spot).toBe(7000)
    expect(graph.prices[0]).toBeCloseTo(6300, 0)
    expect(graph.prices.at(-1)).toBeCloseTo(7700, 0)
  })

  it('raises a long-vega position when volatility is shifted up', () => {
    // The calendar is the one open trade that is net long vega.
    const calendar = trades().trades.find((t) => t.name === 'Jan Calendar') as Trade
    expect(calendar.greeks.vega).toBeGreaterThan(0)
    const flat = mockRiskGraph(baseRequest({ trade_ids: [calendar.id] }))
    const bumped = mockRiskGraph(baseRequest({ trade_ids: [calendar.id], vol_shift: 0.05 }))
    const index = nearestPriceIndex(flat.prices, flat.spot)
    const flatT0 = flat.lines.find((l) => l.kind === 't0')?.pnl[index] ?? 0
    const bumpedT0 = bumped.lines.find((l) => l.kind === 't0')?.pnl[index] ?? 0
    expect(bumpedT0).toBeGreaterThan(flatT0)
  })

  it('emits one per-trade curve for every selected trade', () => {
    const ids = trades().trades.slice(0, 2).map((t) => t.id)
    const graph = mockRiskGraph(baseRequest({ trade_ids: ids }))
    expect(graph.per_trade.map((p) => p.trade_id)).toEqual(ids)
  })

  it('is empty-safe with no selection', () => {
    const graph = mockRiskGraph(baseRequest())
    expect(graph.lines.length).toBeGreaterThan(0)
    expect(graph.per_trade).toEqual([])
  })
})

describe('resolveGraphDates', () => {
  // The demo book's day: on a later real date its October expiry has
  // passed, which these assertions do not mean to test.
  onDemoDay()
  const legs = [{ expiry: '2026-12-18', strike: 6000, right: 'put' as const, qty: 1, tradeId: 'x' }]

  it('expands the frozen spec vocabulary', () => {
    const dates = resolveGraphDates(['today', '+45d', 'expiry:2026-12-18'], legs)
    expect(dates).toHaveLength(3)
    expect(dates).toContain('2026-12-18')
  })

  it('falls back to the ONE preset, ending on the front expiry', () => {
    const dates = resolveGraphDates(null, legs)
    expect(dates.at(-1)).toBe('2026-12-18')
    expect(dates.length).toBeGreaterThanOrEqual(5)
  })

  // As on the server: an `expiry:` spec is an expiration line whether or not
  // a leg expires that day — the position without the model, drawn at the
  // model's expiration, is one.
  it('keeps an expiry spec an expiration line even with no leg on that day', () => {
    const days = resolveGraphDays(['today', 'expiry:2026-10-16', '+47d'], legs)
    expect(days.map((day) => day.expiry)).toEqual([false, true, false])
    expect(resolveGraphDays(['+10d', 'expiry:2026-12-18'], legs).map((day) => day.expiry)).toEqual([
      false,
      true,
    ])
  })
})

describe('POST /what-if', () => {
  // The mock values everything on its own pinned day (`MOCK_TODAY`), never
  // the browser's: at spot on that day the answer is the dashboard P&L.
  const today = () => MOCK_TODAY
  const whatIfRequest = (id: string): WhatIfRequest => ({
    trade_ids: [id],
    price: MOCK_SPOT,
    date: today(),
    vol_shift: 0,
    include_realized: true,
    model_legs: [],
  })

  it('answers with P&L and position greeks from the same engine', () => {
    const trade = trades().trades[0] as Trade
    const result = mockWhatIf(whatIfRequest(trade.id))
    expect(result.pnl).toBeCloseTo(trade.pnl_total, 0)
    expect(Number.isFinite(result.greeks.vega)).toBe(true)
  })

  /** Same toggle as the curves: at spot and today the answer must land on
   *  pnl_total with realised in, and on pnl_open with it out. */
  it('honours include_realized, defaulting to true when the field is absent', () => {
    const trade = trades().trades[0] as Trade
    const open = mockWhatIf({ ...whatIfRequest(trade.id), include_realized: false })
    expect(open.pnl).toBeCloseTo(trade.pnl_open, 0)
    expect(open.pnl).not.toBeCloseTo(trade.pnl_total, 0)
    // The server declares the field optional with a `true` default.
    const withoutFlag = { trade_ids: [trade.id], price: MOCK_SPOT, date: today(), vol_shift: 0 }
    expect(mockWhatIf(withoutFlag as WhatIfRequest).pnl).toBeCloseTo(trade.pnl_total, 0)
  })
})

describe('GET /reconciliation and /warnings', () => {
  it('compares quantities only and flags the cross-trade netting', () => {
    const response = mockRequest('/reconciliation') as ReconciliationResponse
    const netted = response.rows.find((row) => row.tos_code === 'SPX270115P7400')
    expect(netted?.status).toBe('qty_mismatch')
    expect(response.rows.some((row) => row.status === 'unassigned')).toBe(true)
    expect(response.note).toMatch(/broker\/tax lots/)
  })

  it('sorts warnings worst-first and includes the quarantine', () => {
    const response = mockRequest('/warnings') as WarningsResponse
    expect(response.warnings[0]?.severity).toBe('error')
    expect(response.warnings.some((w) => w.code === 'duplicate_execution_claim')).toBe(true)
    expect(response.warnings.some((w) => w.code === 'unassigned_account_position')).toBe(true)
  })
})

describe('mock routing through the API client', () => {
  it('serves GET and POST routes when mock mode is forced', async () => {
    setMockMode('forced')
    const warnings = await apiFetch<WarningsResponse>('/warnings', { method: 'GET' })
    expect(warnings.warnings.length).toBeGreaterThan(0)
    const reload = await apiFetch<{ reloaded: boolean }>('/reload', {
      method: 'POST',
      body: JSON.stringify({}),
    })
    expect(reload.reloaded).toBe(true)
  })

  it('turns an unknown route into a 404 ApiError rather than a raw throw', async () => {
    setMockMode('forced')
    await expect(apiFetch('/nope', { method: 'GET' })).rejects.toBeInstanceOf(ApiError)
    await expect(apiFetch('/nope', { method: 'GET' })).rejects.toMatchObject({ status: 404 })
  })
})

describe('the trade source (sheet / CSV)', () => {
  const source = () => mockRequest('/trades/source') as TradeSourceResponse
  const putSource = (body: TradeSourceRequest) =>
    apiFetch<TradeSourceResponse>('/trades/source', { method: 'PUT', body: JSON.stringify({ source: body }) })
  const probeSource = (body: TradeSourceRequest) =>
    apiFetch<TradeSourceResponse>('/trades/source/probe', {
      method: 'POST',
      body: JSON.stringify({ source: body }),
    })

  beforeEach(() => {
    setMockMode('forced')
    resetMockTradeSource()
  })

  it('GET answers the demo fallback shape when nothing has been chosen', () => {
    const body = source()
    expect(body.kind).toBe('demo')
    expect(body.label).toBe('fixtures/demo/legs.csv')
    expect(body.tab).toBeNull()
    // The source counts the whole book: the SPX group's trades and ACME's one.
    expect(body.open_trades).toBe(trades().trades.length + 1)
  })

  it('PUT a sheet url makes kind "sheet" with a masked label carrying no 20-char id', async () => {
    const loaded = await putSource({ kind: 'sheet', url: 'https://docs.google.com/spreadsheets/d/x', tab: 'Legs' })
    expect(loaded.kind).toBe('sheet')
    expect(loaded.tab).toBe('Legs')
    expect(loaded.label).not.toBeNull()
    // No 20+-char id may ever appear in a label the mock hands back.
    expect(loaded.label ?? '').not.toMatch(/[A-Za-z0-9_-]{20,}/)
    expect(source().kind).toBe('sheet')
  })

  it('PUT a bad host is a 422 invalid-trade-source', async () => {
    await expect(putSource({ kind: 'sheet', url: 'https://example.com/not-a-sheet' })).rejects.toMatchObject({
      status: 422,
    })
    expect(source().kind).toBe('demo')
  })

  it('PUT a url containing "not-shared" is a 422 whose slug is sheet-not-shared', async () => {
    const error = await putSource({
      kind: 'sheet',
      url: 'https://docs.google.com/spreadsheets/d/not-shared-id',
    }).catch((e: unknown) => e)
    expect(error).toBeInstanceOf(ApiError)
    const api = error as ApiError
    expect(api.status).toBe(422)
    expect(api.problem?.type?.split('/').pop()).toBe('sheet-not-shared')
  })

  it('a probe changes nothing: GET before and after agree on the loaded source', async () => {
    const before = source()
    await probeSource({ kind: 'csv', path: MOCK_CSV_PATH })
    const after = source()
    // `fetched_at` is a fresh timestamp on every GET by design; everything
    // that actually reflects the loaded source must be untouched by a probe.
    expect(after).toMatchObject({
      kind: before.kind,
      label: before.label,
      tab: before.tab,
      path: before.path,
      recent: before.recent,
    })
  })

  it('DELETE returns to the demo fallback and pushes the cleared source onto recent', async () => {
    await putSource({ kind: 'csv', path: MOCK_CSV_PATH })
    expect(source().kind).toBe('csv')

    const back = await apiFetch<TradeSourceResponse>('/trades/source', { method: 'DELETE' })
    expect(back.kind).toBe('demo')
    expect(back.recent).toHaveLength(1)
    expect(back.recent[0]).toMatchObject({ kind: 'csv', label: MOCK_CSV_PATH })
    expect(source().kind).toBe('demo')
  })
})

describe('mockRiskGraph t0_greeks', () => {
  // The demo book's day: on a later real date its October expiry has
  // passed, which these assertions do not mean to test.
  onDemoDay()
  it('gives one value per price, keyed to the T+0 line', () => {
    const ids = trades().trades.map((t) => t.id)
    const graph = mockRiskGraph(baseRequest({ trade_ids: ids }))
    const g = graph.t0_greeks
    expect(g?.key).toBe('t0')
    expect(g?.delta).toHaveLength(graph.prices.length)
    expect(g?.gamma).toHaveLength(graph.prices.length)
    expect(g?.theta).toHaveLength(graph.prices.length)
    expect(g?.vega).toHaveLength(graph.prices.length)
    expect(g?.weighted_vega).toHaveLength(graph.prices.length)
  })

  it('is finite at spot, and delta is non-zero for the demo book', () => {
    const ids = trades().trades.map((t) => t.id)
    const graph = mockRiskGraph(baseRequest({ trade_ids: ids }))
    const index = nearestPriceIndex(graph.prices, graph.spot)
    const g = graph.t0_greeks
    expect(g?.delta[index]).not.toBe(0)
    for (const row of [g?.gamma, g?.theta, g?.vega, g?.weighted_vega]) {
      expect(Number.isFinite(row?.[index])).toBe(true)
    }
  })

  it('follows the position: the short strangle carries the flipped (short) signs', () => {
    // Oct Strangle sells both legs outright — the one demo spec that is
    // unambiguously "short options" rather than a spread — so its t0 vega
    // and theta show the textbook short-option signs (vega < 0, theta > 0),
    // the flip of a naked long option's (vega > 0, theta < 0).
    const strangle = trades().trades.find((t) => t.name === 'Oct Strangle') as Trade
    const graph = mockRiskGraph(baseRequest({ trade_ids: [strangle.id] }))
    const index = nearestPriceIndex(graph.prices, graph.spot)
    const g = graph.t0_greeks
    expect(g?.vega[index]).toBeLessThan(0)
    expect(g?.theta[index]).toBeGreaterThan(0)
  })

  it('follows the position: the calendar (net long vega) carries positive vega', () => {
    // The calendar is the one open trade that is net long vega (see "raises a
    // long-vega position…" above). It is a spread, not a naked long option,
    // so unlike the strangle its theta need not carry a single clean sign.
    const calendar = trades().trades.find((t) => t.name === 'Jan Calendar') as Trade
    const graph = mockRiskGraph(baseRequest({ trade_ids: [calendar.id] }))
    const index = nearestPriceIndex(graph.prices, graph.spot)
    expect(graph.t0_greeks?.vega[index]).toBeGreaterThan(0)
  })

  it('names the weighted-vega reference the way the server does', () => {
    const ids = trades().trades.map((t) => t.id)
    const graph = mockRiskGraph(baseRequest({ trade_ids: ids }))
    expect(graph.t0_greeks?.weighted_vega_reference).toBe('30d')
  })

  it('moves vega when the vol shift moves', () => {
    const calendar = trades().trades.find((t) => t.name === 'Jan Calendar') as Trade
    const flat = mockRiskGraph(baseRequest({ trade_ids: [calendar.id] }))
    const bumped = mockRiskGraph(baseRequest({ trade_ids: [calendar.id], vol_shift: 0.05 }))
    const index = nearestPriceIndex(flat.prices, flat.spot)
    expect(bumped.t0_greeks?.vega[index]).not.toBe(flat.t0_greeks?.vega[index])
  })

  it('keeps gamma at finer resolution than 2dp, unlike the other rounded rows', () => {
    // Gamma is dollars-of-delta per index point — routinely two orders of
    // magnitude smaller than the other greeks for a single trade — while the
    // strip formats it at 4dp (`GREEK_DP.gamma`). Rounding it like the
    // others (2dp) would flatten most of a single trade's gamma row to 0.
    const flyOrCalendar = trades().trades.find((t) => t.name === 'Dec Fly') as Trade
    const graph = mockRiskGraph(baseRequest({ trade_ids: [flyOrCalendar.id] }))
    const gamma = graph.t0_greeks?.gamma ?? []
    const quantizedTo2dp = gamma.every((v) => Math.abs(v - Math.round(v * 100) / 100) < 1e-9)
    expect(quantizedTo2dp).toBe(false)
    // And it should not collapse to a flat run of zeros across the window.
    expect(gamma.filter((v) => v === 0).length).toBeLessThan(gamma.length / 4)
  })

  it('is null when the date list has no T+0 line', () => {
    const ids = trades().trades.map((t) => t.id)
    const graph = mockRiskGraph(baseRequest({ trade_ids: ids, dates: ['+5d'] }))
    expect(graph.lines.some((l) => l.kind === 't0')).toBe(false)
    expect(graph.t0_greeks).toBeNull()
  })
})

/* ---------- the option chain and modeled legs ---------- */

/** The demo book's valuation day: the strangle is 46 days out, the condor 81. */
function onDemoDay(): void {
  beforeEach(() => {
    vi.useFakeTimers({ toFake: ['Date'] })
    vi.setSystemTime(new Date(2026, 7, 31, 11, 0, 0))
  })
  afterEach(() => vi.useRealTimers())
}

const leg = (strike: number, right: 'call' | 'put', qty: number, expiry = '2026-10-16'): ModelLeg => ({
  contract: {
    underlying: 'SPX',
    root: 'SPX',
    expiry,
    settlement: 'am',
    strike,
    right,
    multiplier: 100,
  },
  qty,
})

describe('GET /chain/expirations', () => {
  onDemoDay()
  const listed = () => mockExpirations('2026-08-31')
  const find = (expiry: string, root: string) =>
    listed().find((e) => e.expiry === expiry && e.root === root)

  it('lists a third Friday twice: SPX/AM monthly and SPXW/PM weekly', () => {
    expect(find('2026-10-16', 'SPX')).toEqual({
      expiry: '2026-10-16',
      dte: 46,
      root: 'SPX',
      settlement: 'am',
      kind: 'monthly',
    })
    expect(find('2026-10-16', 'SPXW')).toMatchObject({ settlement: 'pm', kind: 'weekly' })
  })

  it('lists every weekday as a daily out to 35 days, Fridays as weeklies, never a weekend', () => {
    expect(find('2026-08-31', 'SPXW')).toMatchObject({ dte: 0, kind: 'daily' })
    expect(find('2026-09-04', 'SPXW')?.kind).toBe('weekly')
    expect(find('2026-09-05', 'SPXW')).toBeUndefined()
    expect(find('2026-10-05', 'SPXW')?.kind).toBe('daily')
    // Past 35 days only Fridays remain.
    expect(find('2026-10-06', 'SPXW')).toBeUndefined()
    expect(find('2026-10-09', 'SPXW')?.kind).toBe('weekly')
  })

  it('adds quarterlies on the last weekday of a quarter, unless already listed', () => {
    // 30 Sep is inside the dailies, so it stays a daily.
    expect(find('2026-09-30', 'SPXW')?.kind).toBe('daily')
    expect(find('2026-12-31', 'SPXW')?.kind).toBe('quarterly')
  })

  it('carries monthlies two years out and sorts by date, SPX before SPXW', () => {
    const all = listed()
    expect(find('2028-08-18', 'SPX')?.kind).toBe('monthly')
    expect((all.at(-1)?.expiry ?? '') <= '2028-08-31').toBe(true)
    const keys = all.map((e) => `${e.expiry}|${e.root}`)
    expect(keys).toEqual([...keys].sort())
    expect(new Set(keys).size).toBe(keys.length)
  })

  it('is what the route answers, as of today', () => {
    const response = mockRequest('/chain/expirations') as ChainExpirationsResponse
    expect(response.underlying).toBe('SPX')
    expect(response.expirations).toEqual(listed())
  })
})

describe('POST /chain', () => {
  onDemoDay()

  it('densifies the strike grid near the money for near expiries', () => {
    expect(mockStrikes(10)).toContain(7705)
    expect(mockStrikes(46)).toContain(7710)
    expect(mockStrikes(46)).not.toContain(7705)
    expect(mockStrikes(120)).not.toContain(7710)
    expect(mockStrikes(120)).toContain(7725)
  })

  it('answers every listed strike, ascending, both sides, with the spot and a forward', () => {
    const chain = mockOptionChain({ expiry: '2026-10-16', root: 'SPX' })
    expect(chain).toMatchObject({ expiry: '2026-10-16', root: 'SPX', settlement: 'am', dte: 46 })
    expect(chain.spot).toBe(MOCK_SPOT)
    expect(chain.forward).toBeGreaterThan(chain.spot)
    const strikes = chain.rows.map((row) => row.strike)
    expect(strikes).toEqual(mockStrikes(46))
    expect(chain.rows.every((row) => row.call?.contract.right === 'call' && row.put?.contract.right === 'put')).toBe(
      true,
    )
  })

  it('quotes a held contract exactly as the positions table does', () => {
    const chain = mockOptionChain({ expiry: '2026-10-16', root: 'SPX' })
    const held = trades().trades.flatMap((t) => t.legs).find((l) => l.contract.tos_code === 'SPX261016P7200')
    const quoted = chain.rows.find((row) => row.strike === 7200)?.put
    expect(quoted?.contract).toEqual(held?.contract)
    expect(quoted).toMatchObject({ mark: held?.mark, bid: held?.bid, ask: held?.ask, iv: held?.iv })
  })

  it('has no mark for a contract worth nothing, and no greeks either', () => {
    const chain = mockOptionChain({ expiry: '2026-09-01', root: 'SPXW' })
    const far = chain.rows.at(-1)?.call
    expect(far?.mark).toBeNull()
    expect(far?.greeks).toBeNull()
  })

  it('is a 404 for an expiration that is not listed, a 400 for a malformed body', async () => {
    setMockMode('forced')
    const missing = await apiFetch('/chain', {
      method: 'POST',
      body: JSON.stringify({ expiry: '2026-10-17', root: 'SPX' }),
    }).catch((e: unknown) => e)
    expect((missing as ApiError).status).toBe(404)
    const bad = await apiFetch('/chain', { method: 'POST', body: '{}' }).catch((e: unknown) => e)
    expect((bad as ApiError).status).toBe(400)
  })

  it('is served at POST /chain', () => {
    const chain = mockRequest('/chain', {
      method: 'POST',
      body: JSON.stringify({ expiry: '2026-11-20', root: 'SPX' }),
    }) as OptionChainResponse
    expect(chain.dte).toBe(81)
  })
})

describe('modeled legs', () => {
  onDemoDay()
  const ids = () => trades().trades.map((t) => t.id)
  const at = (graph: ReturnType<typeof mockRiskGraph>, key: string, price: number): number => {
    const line = graph.lines.find((l) => l.key === key)
    return line?.pnl[nearestPriceIndex(graph.prices, price)] ?? Number.NaN
  }
  const MODEL = [leg(7500, 'put', -1), leg(7400, 'put', 1)]

  it('adds nothing to T+0 at spot: a modeled leg is entered at its current mark', () => {
    const plain = mockRiskGraph(baseRequest({ trade_ids: ids(), price_range: { min: 7000, max: 8500 }, points: 301 }))
    const modeled = mockRiskGraph(
      baseRequest({ trade_ids: ids(), price_range: { min: 7000, max: 8500 }, points: 301, model_legs: MODEL }),
    )
    expect(at(modeled, 't0', MOCK_SPOT)).toBeCloseTo(at(plain, 't0', MOCK_SPOT), 1)
    // …while the expiration line moves: the put spread pays below 7500.
    expect(at(modeled, 'expiry', 7300) - at(plain, 'expiry', 7300)).toBeLessThan(-5000)
  })

  it('draws the model as its own per-trade curve', () => {
    const graph = mockRiskGraph(baseRequest({ trade_ids: ids(), model_legs: MODEL }))
    expect(graph.per_trade.map((curve) => curve.trade_id)).toContain('model')
  })

  it('reads an empty trade list plus a model as the model alone', () => {
    const alone = mockRiskGraph(baseRequest({ trade_ids: [], model_legs: MODEL }))
    expect(new Set(alone.per_trade.map((c) => c.trade_id))).toEqual(new Set(['model']))
  })

  it('sums the same contract and drops a leg that nets to zero', () => {
    const graph = mockRiskGraph(
      baseRequest({ trade_ids: ids(), model_legs: [leg(7500, 'put', 1), leg(7500, 'put', -1)] }),
    )
    expect(graph.per_trade.map((c) => c.trade_id)).not.toContain('model')
  })

  it('refuses what the server refuses: a zero, fractional or oversized qty, or 65 legs', () => {
    for (const qty of [0, 1.5, 1000]) {
      expect(() => mockRiskGraph(baseRequest({ trade_ids: ids(), model_legs: [leg(7500, 'put', qty)] }))).toThrow(
        /non-zero integer/,
      )
    }
    const many = Array.from({ length: 65 }, (_, i) => leg(6000 + i * 25, 'put', 1))
    expect(() => mockRiskGraph(baseRequest({ trade_ids: ids(), model_legs: many }))).toThrow(/at most 64/)
  })

  it('carries the model into the what-if, worth nothing at spot today', () => {
    const request: WhatIfRequest = {
      trade_ids: ids(),
      price: MOCK_SPOT,
      date: MOCK_TODAY,
      vol_shift: 0,
      include_realized: true,
      model_legs: [],
    }
    const plain = mockWhatIf(request)
    const modeled = mockWhatIf({ ...request, model_legs: MODEL })
    expect(modeled.pnl).toBeCloseTo(plain.pnl, 1)
    expect(modeled.greeks.delta).not.toBeCloseTo(plain.greeks.delta, 2)
  })

  it('POST /portfolio: the model alone has zero P&L and greeks of its own', () => {
    const stats = mockRequest('/portfolio', {
      method: 'POST',
      body: JSON.stringify({ ids: [], model_legs: MODEL }),
    }) as PortfolioStats
    expect(stats.count).toBe(0)
    expect(stats.pnl_total).toBeCloseTo(0, 6)
    // Short the 7500 put, long the 7400: a bull put spread, long delta.
    expect(stats.greeks.delta).toBeGreaterThan(0)
    const book = mockRequest('/portfolio', {
      method: 'POST',
      body: JSON.stringify({ ids: ids(), model_legs: [] }),
    }) as PortfolioStats
    expect(book.count).toBe(ids().length)
    expect(book).toEqual(mockRequest(`/portfolio?ids=${ids().join(',')}`))
  })

  // The mock's documented simplification: one single-leg order per netted
  // leg at its own mark. The real grouping into spreads is the server's.
  it('POST /model/orders writes one single per netted leg, at its mark', () => {
    const post = (model_legs: ModelLeg[]) =>
      mockRequest('/model/orders', { method: 'POST', body: JSON.stringify({ model_legs }) }) as ModelOrdersResponse
    const weekly: ModelLeg = {
      contract: { ...leg(7700, 'call', 2).contract, root: 'SPXW', settlement: 'pm' },
      qty: 2,
    }
    const response = post([leg(7500, 'put', -1), leg(7500, 'put', -1), weekly])
    expect(response.orders.map((order) => [order.strategy, order.side, order.qty])).toEqual([
      ['single', 'sell', 2],
      ['single', 'buy', 2],
    ])
    const [put, call] = response.orders
    expect(put!.line).toMatch(/^SELL -2 SPX 100 16 OCT 26 \[AM\] 7500 PUT @\d+\.\d{2} LMT$/)
    expect(call!.line).toMatch(/^BUY \+2 SPX 100 \(Weeklys\) 16 OCT 26 7700 CALL @\d+\.\d{2} LMT$/)
    expect(put!.legs).toEqual([{ contract: expect.objectContaining({ tos_code: 'SPX261016P7500' }), qty: -2 }])
    expect(put!.line.endsWith(`@${put!.net_price!.toFixed(2)} LMT`)).toBe(true)
    expect(response.text).toBe(`${put!.line}\n${call!.line}\n`)
    expect(post([])).toEqual({ orders: [], text: '' })
    expect(post([leg(7500, 'put', 1), leg(7500, 'put', -1)])).toEqual({ orders: [], text: '' })
    expect(() => post([leg(7500, 'put', 1000)])).toThrow(/non-zero integer/)
  })

  it('PUT /model/contracts registers every contract as quoted', () => {
    const response = mockRequest('/model/contracts', {
      method: 'PUT',
      body: JSON.stringify({ contracts: MODEL.map((l) => l.contract) }),
    }) as SetModelContractsResponse
    expect(response).toEqual({ contracts: 2, quoted: 2, missing: [], refreshed: true, detail: null })
    const tooMany = Array.from({ length: 65 }, (_, i) => leg(6000 + i * 25, 'put', 1).contract)
    expect(() =>
      mockRequest('/model/contracts', { method: 'PUT', body: JSON.stringify({ contracts: tooMany }) }),
    ).toThrow(/at most 64/)
  })
})

describe('XSP (Mini-SPX): one tenth of SPX', () => {
  onDemoDay()
  // These pin the fallback's arithmetic: XSP with no quotes of its own.
  beforeEach(() => setMockXspOwnQuotes(false))
  afterEach(() => resetMockUnderlying())
  const DEC = '2026-12-18'
  const xspLeg = (strike: number, right: 'call' | 'put', qty: number, expiry = DEC): ModelLeg => ({
    contract: { underlying: 'XSP', root: 'XSP', expiry, settlement: 'pm', strike, right, multiplier: 100 },
    qty,
  })
  const range = { min: 5000, max: 9000 }

  it('draws ten XSP 650 puts exactly like one SPX 6500 put, on every line and in the T+0 greeks', () => {
    const xsp = mockRiskGraph(
      baseRequest({ price_range: range, points: 201, model_legs: [xspLeg(650, 'put', 10)] }),
    )
    const spx = mockRiskGraph(
      baseRequest({ price_range: range, points: 201, model_legs: [leg(6500, 'put', 1, DEC)] }),
    )
    expect(xsp.lines.map((l) => l.key)).toEqual(spx.lines.map((l) => l.key))
    for (const [i, line] of xsp.lines.entries()) {
      line.pnl.forEach((value, j) => expect(value).toBeCloseTo(spx.lines[i]!.pnl[j]!, 6))
    }
    for (const greek of ['delta', 'gamma', 'theta', 'vega'] as const) {
      xsp.t0_greeks![greek].forEach((value, j) =>
        expect(value).toBeCloseTo(spx.t0_greeks![greek][j]!, 6),
      )
    }
  })

  it('keeps an XSP leg off the SPX axis: the default range is set by the proxy strike', () => {
    const xsp = mockRiskGraph(baseRequest({ model_legs: [xspLeg(650, 'put', 1)] }))
    expect(xsp.prices[0]).toBeGreaterThan(5000)
    const spx = mockRiskGraph(baseRequest({ model_legs: [leg(6500, 'put', 1, DEC)] }))
    expect(xsp.prices).toEqual(spx.prices)
  })

  it('prices the what-if the same way', () => {
    const request: WhatIfRequest = {
      trade_ids: [],
      price: 6800,
      date: '2026-11-02',
      vol_shift: 0,
      include_realized: true,
      model_legs: [xspLeg(650, 'put', 10)],
    }
    const xsp = mockWhatIf(request)
    const spx = mockWhatIf({ ...request, model_legs: [leg(6500, 'put', 1, DEC)] })
    expect(xsp.pnl).toBeCloseTo(spx.pnl, 6)
    expect(xsp.greeks.delta).toBeCloseTo(spx.greeks.delta, 6)
    expect(xsp.greeks.vega).toBeCloseTo(spx.greeks.vega, 6)
  })

  it('carries an XSP Hedge in the demo book, priced and listed as XSP', () => {
    const hedge = trades().trades.find((t) => t.name === 'XSP Hedge')!
    expect(hedge).toBeDefined()
    const [only] = hedge.legs
    expect(only!.qty).toBe(10)
    expect(only!.contract).toMatchObject({
      underlying: 'XSP',
      root: 'XSP',
      settlement: 'pm',
      strike: 650,
      tos_code: 'XSP261218P650',
      osi: 'XSP   261218P00650000',
    })
    // Its mark is a tenth of the SPX 6500 put's, as the chain says.
    const chain = mockOptionChain({ expiry: DEC, root: 'SPX' })
    const spx6500 = chain.rows.find((r) => r.strike === 6500)!.put!
    expect(only!.mark).toBeCloseTo(spx6500.mark! / 10, 1)
    // ten XSP puts hedge like one SPX put: the leg's delta is a tenth of the proxy's.
    expect(only!.greeks.delta).toBeCloseTo(spx6500.greeks!.delta / 10, 2)
  })

  describe('chain', () => {
    const spx = () => mockOptionChain({ expiry: DEC, root: 'SPXW' })
    const xsp = () => mockOptionChain({ expiry: DEC, root: 'SPXW', underlying: 'XSP' })

    it('is the SPX chain divided by ten, PM, rooted XSP', () => {
      const a = spx()
      const b = xsp()
      expect(b).toMatchObject({ underlying: 'XSP', root: 'XSP', settlement: 'pm', expiry: DEC })
      expect(b.spot).toBeCloseTo(a.spot / 10, 2)
      expect(b.forward).toBeCloseTo(a.forward / 10, 6)
      // Whole-dollar strikes only: XSP lists no .5 strikes (SPX 25-point
      // steps ÷ 10 would be 2.5-point ones).
      expect(b.rows.map((r) => r.strike)).toEqual(
        a.rows.map((r) => r.strike / 10).filter((k) => Number.isInteger(k)),
      )
      expect(b.rows.length).toBeLessThan(a.rows.length)
      expect(b.rows.map((r) => r.strike)).toContain(650)
    })

    it('keeps a fractional strike only when told to (the book holds it)', () => {
      const a = spx()
      expect(xspView(a, (k) => k === 652.5).rows.map((r) => r.strike)).toContain(652.5)
      expect(xspView(a).rows.map((r) => r.strike)).not.toContain(652.5)
    })

    it('answers like Rust: 400 for another underlying or an AM root, XSP as the PM root', () => {
      let thrown: unknown
      try {
        mockOptionChain({ expiry: DEC, root: 'SPXW', underlying: 'NDX' as never })
      } catch (error) {
        thrown = error
      }
      expect(thrown).toMatchObject({
        message: 'a chain must be on SPX or XSP, not NDX',
        problem: { status: 400, type: 'https://wingspan.invalid/problems/bad-request' },
      })
      expect(() => mockOptionChain({ expiry: DEC, root: 'SPX', underlying: 'XSP' })).toThrow(
        /XSP options settle pm/,
      )
      expect(mockOptionChain({ expiry: DEC, root: 'XSP', underlying: 'XSP' }).rows).toEqual(xsp().rows)
    })

    it('divides prices by ten, keeps vol, gives greeks in the option’s own terms, drops volume', () => {
      const a = spx().rows.find((r) => r.strike === 6500)!.put!
      const b = xsp().rows.find((r) => r.strike === 650)!.put!
      expect(b.contract).toMatchObject({
        underlying: 'XSP',
        root: 'XSP',
        settlement: 'pm',
        tos_code: 'XSP261218P650',
        osi: 'XSP   261218P00650000',
      })
      expect(b.mark).toBeCloseTo(a.mark! / 10, 9)
      expect(b.bid).toBeCloseTo(a.bid! / 10, 9)
      expect(b.ask).toBeCloseTo(a.ask! / 10, 9)
      expect(b.iv).toBe(a.iv)
      expect(b.greeks!.delta).toBe(a.greeks!.delta)
      expect(b.greeks!.gamma).toBeCloseTo(a.greeks!.gamma * 10, 12)
      expect(b.greeks!.theta).toBeCloseTo(a.greeks!.theta / 10, 12)
      expect(b.greeks!.vega).toBeCloseTo(a.greeks!.vega / 10, 12)
      expect(b.volume).toBeNull()
      expect(b.open_interest).toBeNull()
    })

    it('answers the same XSP quote the held leg and a modeled leg price from', () => {
      const quote = xsp().rows.find((r) => r.strike === 650)!.put!
      const hedge = trades().trades.find((t) => t.name === 'XSP Hedge')!.legs[0]!
      expect(quote.contract).toEqual(hedge.contract)
      expect(quote.mark).toBeCloseTo(hedge.mark!, 1)
    })

    it('refuses an underlying that is neither SPX nor XSP', () => {
      expect(() =>
        mockOptionChain({ expiry: DEC, root: 'SPXW', underlying: 'NDX' as unknown as 'XSP' }),
      ).toThrow(/SPX or XSP/)
    })
  })

  it('refuses a modeled contract on another index', () => {
    const bad = leg(6500, 'put', 1, DEC)
    bad.contract.underlying = 'NDX'
    expect(() => mockRiskGraph(baseRequest({ model_legs: [bad] }))).toThrow(/SPX or XSP, not NDX/)
  })

  it('writes TOS order lines that say XSP, Weeklys off the third Friday, never [AM]', () => {
    const post = (model_legs: ModelLeg[]) =>
      mockRequest('/model/orders', { method: 'POST', body: JSON.stringify({ model_legs }) }) as ModelOrdersResponse
    const response = post([xspLeg(650, 'put', 1, DEC), xspLeg(660, 'put', -1, '2026-12-11'), leg(7500, 'put', 1)])
    const lines = response.orders.map((o) => o.line)
    expect(lines).toContainEqual(expect.stringMatching(/^BUY \+1 XSP 100 18 DEC 26 650 PUT @\d+\.\d{2} LMT$/))
    expect(lines).toContainEqual(expect.stringMatching(/^SELL -1 XSP 100 \(Weeklys\) 11 DEC 26 660 PUT @\d+\.\d{2} LMT$/))
    expect(lines.filter((l) => l.includes('XSP')).every((l) => !l.includes('[AM]'))).toBe(true)
    expect(lines).toContainEqual(expect.stringMatching(/^BUY \+1 SPX 100 16 OCT 26 \[AM\] 7500 PUT/))
  })
})
