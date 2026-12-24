/** Shares and index units (0.10.0): the mock, the client and the hooks. */

import { QueryClientProvider } from '@tanstack/react-query'
import { renderHook, waitFor } from '@testing-library/react'
import type { ReactNode } from 'react'
import { afterEach, beforeEach, describe, expect, it } from 'vitest'
import { createTestQueryClient, resetAppStore } from '../test/utils'
import { buildRiskGraphRequest, buildWhatIfRequest } from '../lib/graphRequest'
import { DEFAULT_GRAPH } from '../store/appStore'
import { call, errorDetail, errorSlug, setMockMode } from './client'
import { resetMockTradeSource, setMockTradeUnits } from './mock'
import { queryKeys, useModelOrders, usePortfolio, useUnderlyingStats } from './queries'
import type {
  CommitModelResponse,
  ModelOrdersResponse,
  ModelUnit,
  PortfolioStats,
  RiskGraphResponse,
  TradesResponse,
  UnderlyingStats,
  WhatIfResponse,
} from './types'

beforeEach(() => {
  setMockMode('forced')
  resetAppStore()
  resetMockTradeSource()
})
afterEach(() => resetMockTradeSource())

const switchTo = (symbol: string) => call('set_underlying', { request: { symbol } })
const graph = (units: ModelUnit[]) =>
  call<RiskGraphResponse>('risk_graph', { request: buildRiskGraphRequest([], DEFAULT_GRAPH, [], units) })
const orders = (model_units: ModelUnit[]) =>
  call<ModelOrdersResponse>('model_orders', { request: { model_legs: [], model_units } })

function wrapper() {
  const client = createTestQueryClient()
  return ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={client}>{children}</QueryClientProvider>
  )
}

describe('a units-only model', () => {
  it('is a straight line through zero at spot, with no expiry readouts', async () => {
    const data = await graph([{ underlying: 'SPX', qty: 5 }])
    expect(data.lines.map((l) => l.key)).toEqual(['t0'])
    const at = data.prices.indexOf(data.spot)
    expect(data.lines[0]!.pnl[at]).toBeCloseTo(0, 6)
    expect(data.lines[0]!.pnl.at(-1)).toBeCloseTo(5 * (data.prices.at(-1)! - data.spot), 1)
    expect(data).toMatchObject({ terminal: null, front_expiry: null, pop: null, front_atm_iv: null })
    expect(data.sigma_bands.one).toEqual([data.spot, data.spot])
    expect(data.t0_greeks?.delta.every((d) => d === 5)).toBe(true)
    expect(data.max_profit_on_range).toBeCloseTo(data.lines[0]!.pnl.at(-1)!, 6)
  })

  it('counts an XSP unit as a tenth of an SPX point', async () => {
    const stats = await call<PortfolioStats>('portfolio', {
      request: {
        ids: [],
        model_legs: [],
        model_units: [
          { underlying: 'SPX', qty: 5 },
          { underlying: 'XSP', qty: 10 },
        ],
      },
    })
    expect(stats.greeks.delta).toBeCloseTo(6, 9)
    expect(stats.pnl_total).toBeCloseTo(0, 6)
    const whatIf = await call<WhatIfResponse>('what_if', {
      request: buildWhatIfRequest([], DEFAULT_GRAPH, 7760, [], '2026-08-31', [{ underlying: 'XSP', qty: 10 }]),
    })
    expect(whatIf.pnl).toBeCloseTo(10, 6)
    expect(whatIf.greeks.delta).toBeCloseTo(1, 9)
  })

  it('writes a stock line for shares and a note for index units', async () => {
    expect(await orders([{ underlying: 'SPX', qty: 5 }])).toEqual({
      orders: [],
      notes: ['SPX units are not tradable: no order line for +5 SPX.'],
      text: '',
    })
    await switchTo('ACME')
    const answer = await orders([{ underlying: 'ACME', qty: -100 }])
    expect(answer.stock_orders).toEqual([
      { side: 'sell', qty: 100, symbol: 'ACME', price: 187.5, line: 'SELL -100 ACME @187.50 LMT' },
    ])
    expect(answer.text).toBe('SELL -100 ACME @187.50 LMT\n')
  })

  it('refuses what the server refuses', async () => {
    const cases: [ModelUnit[], string, string][] = [
      [
        [{ underlying: 'SPX', qty: 100_001 }],
        'out-of-range',
        'a modeled quantity of 100001 is not a whole number of units between 1 and 100000 either way',
      ],
      [[{ underlying: 'ACME', qty: 1 }], 'bad-request', 'a modeled unit must be on SPX or XSP, not ACME'],
      [
        Array.from({ length: 65 }, () => ({ underlying: 'SPX', qty: 1 })),
        'out-of-range',
        '65 modeled units is more than the 64 a model holds',
      ],
    ]
    for (const [units, slug, detail] of cases) {
      const error = await orders(units).catch((e: unknown) => e)
      expect([errorSlug(error), errorDetail(error)]).toEqual([slug, detail])
    }
  })
})

describe('held units', () => {
  it('join a trade’s value, delta and structure', async () => {
    await switchTo('ACME')
    const before = (await call<TradesResponse>('trades')).trades[0]!
    expect(before).not.toHaveProperty('units')
    setMockTradeUnits(before.id, [{ underlying: 'ACME', qty: 100, avg_cost: 180 }])
    const after = (await call<TradesResponse>('trades')).trades[0]!
    expect(after.units).toEqual([
      { underlying: 'ACME', qty: 100, avg_cost: 180, mark: 187.5, greeks: { delta: 1, gamma: 0, theta: 0, vega: 0 } },
    ])
    expect(after.greeks.delta).toBeCloseTo(before.greeks.delta + 100, 6)
    expect(after.pnl_open).toBeCloseTo(before.pnl_open + 750, 1)
    expect(after.structure.startsWith('100x ACME shares · ')).toBe(true)
  })
})

describe('committing units', () => {
  it('opens, then closes and flips, at one per point with the per-share fee', async () => {
    await switchTo('ACME')
    await call('create_account', { request: { name: 'Shares', fee_per_share: 0.005 } })
    const commit = (qty: number, extra: object) =>
      call<CommitModelResponse>('commit_model', {
        request: {
          legs: [],
          units: [{ underlying: 'ACME', qty }],
          trade_ids: [],
          new_trade_name: null,
          dry_run: false,
          ...extra,
        },
      })
    const opened = await commit(100, { new_trade_name: 'Stock' })
    expect(opened.units).toEqual([{ underlying: 'ACME', qty: 100, price: 187.5, price_source: 'mark' }])
    expect(opened).toMatchObject({ rows_added: 1, fees: 0.5, net_cash: -18750.5 })
    expect(opened.lines[0]).toMatchObject({ tos_code: 'ACME', side: 'buy', qty: 100 })
    const flipped = await commit(-150, { trade_ids: [opened.trade!.id] })
    expect(flipped).toMatchObject({ rows_closed: 1, rows_added: 1, rows_split: 0 })
    expect(flipped.lines.map((l) => [l.action, l.qty])).toEqual([
      ['close', 100],
      ['open', 50],
    ])
  })

  it('charges index units nothing and validates the per-share fee', async () => {
    await call('create_account', { request: { name: 'Index', fee_per_share: 0.01 } })
    const answer = await call<CommitModelResponse>('commit_model', {
      request: {
        legs: [],
        units: [{ underlying: 'SPX', qty: 10, price: 7700 }],
        trade_ids: [],
        new_trade_name: 'Units',
        dry_run: true,
      },
    })
    expect(answer).toMatchObject({ fees: 0, net_cash: -77000 })
    const error = await call('create_account', { request: { name: 'Bad', fee_per_share: 1.5 } }).catch(
      (e: unknown) => e,
    )
    expect(errorSlug(error)).toBe('out-of-range')
  })
})

describe('underlying_stats', () => {
  it('answers each product with a day range and the 30-day expiration', async () => {
    const spx = await call<UnderlyingStats>('underlying_stats', { request: { underlying: 'SPX' } })
    expect(spx).toMatchObject({ underlying: 'SPX', session: '2026-08-31', iv_days: 30 })
    expect(spx.high!).toBeGreaterThan(spx.low!)
    expect(spx.iv).toBeGreaterThan(0)
    // 30 Sep is exactly 30 days out, so it is used alone.
    expect(spx.iv_expiries).toEqual(['2026-09-30'])
    const xsp = await call<UnderlyingStats>('underlying_stats', { request: { underlying: 'XSP' } })
    expect(xsp.open!).toBeLessThan(1000)
    const error = await call('underlying_stats', { request: { underlying: 'ACME' } }).catch((e: unknown) => e)
    expect(errorDetail(error)).toBe('a quote must be on SPX or XSP, not ACME')
  })

  it('is asked only when enabled', async () => {
    const off = renderHook(() => useUnderlyingStats('SPX', false), { wrapper: wrapper() })
    expect(off.result.current.fetchStatus).toBe('idle')
    const on = renderHook(() => useUnderlyingStats('SPX'), { wrapper: wrapper() })
    await waitFor(() => expect(on.result.current.data?.underlying).toBe('SPX'))
  })
})

describe('the hooks with units alone', () => {
  it('ask for the portfolio and the orders', async () => {
    const units = [{ underlying: 'SPX', qty: 2 }]
    const { result } = renderHook(
      () => ({ stats: usePortfolio([], [], units), orders: useModelOrders([], units) }),
      { wrapper: wrapper() },
    )
    await waitFor(() => expect(result.current.stats.data?.greeks.delta).toBeCloseTo(2, 9))
    await waitFor(() => expect(result.current.orders.data?.notes).toHaveLength(1))
  })

  it('keep the key and body of a request without units as they were', () => {
    expect(queryKeys.portfolio(['b', 'a'], [], 'SPX')).toEqual(['portfolio', 'a,b', [], 'SPX'])
    expect(queryKeys.modelOrders([], 'SPX')).toEqual(['model-orders', [], 'SPX'])
    expect(buildRiskGraphRequest([], DEFAULT_GRAPH)).not.toHaveProperty('model_units')
    expect(buildWhatIfRequest(['a'], DEFAULT_GRAPH, 100)).not.toHaveProperty('model_units')
  })
})
