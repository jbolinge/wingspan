/** The active underlying: the mock's routes, the keys, the hand-over. */

import { QueryClientProvider } from '@tanstack/react-query'
import { act, renderHook, waitFor } from '@testing-library/react'
import type { ReactNode } from 'react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { createTestQueryClient, resetAppStore } from '../test/utils'
import { useAppStore } from '../store/appStore'
import { call, errorDetail, errorSlug, setMockMode } from './client'
import {
  resetMockTradeSource,
  setMockDelayedStock,
  setMockXspOwnQuotes,
  startMockEvents,
} from './mock'
import {
  queryKeys,
  useGroupHandover,
  useGroupReady,
  useRiskGraph,
  useSetUnderlying,
  useTrades,
} from './queries'
import type {
  ChainExpirationsResponse,
  MarketSnapshot,
  OptionChainResponse,
  RiskGraphRequest,
  TradesResponse,
  UnderlyingsResponse,
} from './types'

beforeEach(() => {
  setMockMode('forced')
  resetAppStore()
  resetMockTradeSource()
})
afterEach(() => {
  resetMockTradeSource()
  vi.restoreAllMocks()
})

const underlyings = () => call<UnderlyingsResponse>('underlyings')
const switchTo = (symbol: string) => call<UnderlyingsResponse>('set_underlying', { request: { symbol } })

describe('the mock’s underlyings', () => {
  it('lists SPX first with per-group counts, and no note for an index', async () => {
    const answer = await underlyings()
    expect(answer).toMatchObject({ active: 'SPX', products: ['SPX', 'XSP'], note: null, recent: [] })
    expect(answer.underlyings).toEqual([
      { symbol: 'SPX', open_trades: 5, closed_trades: 2 },
      { symbol: 'ACME', open_trades: 1, closed_trades: 0 },
    ])
  })

  it('switches, answers per group, and notes a stock', async () => {
    const answer = await switchTo('acme')
    expect(answer).toMatchObject({ active: 'ACME', products: ['ACME'], recent: ['ACME'] })
    expect(answer.note).toMatch(/^ACME options are American-style\./)
    const trades = await call<TradesResponse>('trades')
    expect(trades.underlying).toBe('ACME')
    expect(trades.trades.map((t) => t.name)).toEqual(['ACME Put Spread'])
    const snapshot = await call<MarketSnapshot>('market_snapshot')
    expect(snapshot.spot).toMatchObject({ symbol: 'ACME', last: 187.5 })
    expect(snapshot.product_spots).toEqual([])
    const listing = await call<ChainExpirationsResponse>('chain_expirations')
    expect(listing.underlying).toBe('ACME')
    expect(new Set(listing.expirations.map((e) => e.root))).toEqual(new Set(['ACME']))
    const first = listing.expirations[0]!
    const chain = await call<OptionChainResponse>('option_chain', {
      request: { expiry: first.expiry, root: 'ACME' },
    })
    expect(chain.spot).toBe(187.5)
    const strikes = chain.rows.map((r) => r.strike)
    expect(strikes).toContain(172.5)
    expect((await switchTo('SPX')).recent).toEqual(['ACME'])
  })

  it('refuses an unknown or reserved symbol and changes nothing', async () => {
    const unknown = await switchTo('ZZZZ').catch((e: unknown) => e)
    expect(errorSlug(unknown)).toBe('underlying-unavailable')
    expect(errorDetail(unknown)).toBe('No price for ZZZZ: the demo has prices for SPX, XSP and ACME only')
    const vix = await switchTo('VIX').catch((e: unknown) => e)
    expect(errorSlug(vix)).toBe('bad-request')
    expect((await underlyings()).active).toBe('SPX')
  })

  it('answers 404 with the sentence for another group’s id', async () => {
    const error = await call('portfolio', { request: { ids: ['acme-put-spread-2026-08-25'] } }).catch(
      (e: unknown) => e,
    )
    expect(errorDetail(error)).toBe(
      'trade "acme-put-spread-2026-08-25" is on ACME; switch to ACME to see it',
    )
  })

  it('serves XSP on its own listing, and says when it falls back', async () => {
    const listing = await call<ChainExpirationsResponse>('chain_expirations', { request: { underlying: 'XSP' } })
    expect(listing.underlying).toBe('XSP')
    expect(new Set(listing.expirations.map((e) => e.root))).toEqual(new Set(['XSP']))
    const dec = { expiry: '2026-12-18', root: 'XSP', underlying: 'XSP' }
    const own = await call<OptionChainResponse>('option_chain', { request: dec })
    expect(own.priced_from).toBeUndefined()
    expect(own.spot).toBe(775.03)
    expect(own.rows.find((r) => r.strike === 650)!.put!.volume).not.toBeNull()
    const snapshot = await call<MarketSnapshot>('market_snapshot')
    expect(snapshot.product_spots).toMatchObject([{ symbol: 'XSP', last: 775.03 }])

    setMockXspOwnQuotes(false)
    const proxy = await call<OptionChainResponse>('option_chain', { request: dec })
    expect(proxy.priced_from).toBe('SPXW')
    const degraded = (await call<MarketSnapshot>('market_snapshot')).degraded
    expect(degraded.some((d) => d.startsWith('XSP priced from SPX (no XSP quotes from'))).toBe(true)
  })

  it('marks a delayed stock price when asked, and emits the switch’s events', async () => {
    const seen: [string, unknown][] = []
    const stop = startMockEvents((event, payload) => seen.push([event, payload]))
    seen.length = 0
    setMockDelayedStock(true)
    await switchTo('ACME')
    stop()
    expect(seen[0]).toEqual(['trades_changed', { reason: 'underlying' }])
    expect(seen[1]?.[0]).toBe('snapshot')
    const degraded = (await call<MarketSnapshot>('market_snapshot')).degraded
    expect(degraded).toContain('ACME price is 15 minutes delayed (your Theta Data stock plan)')
  })
})

function harness() {
  const client = createTestQueryClient()
  client.setDefaultOptions({ queries: { retry: false, gcTime: 60_000 } })
  const wrapper = ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={client}>{children}</QueryClientProvider>
  )
  return { client, wrapper }
}

const request: RiskGraphRequest = {
  trade_ids: ['oct-strangle-2026-08-24'],
  price_range: null,
  points: 21,
  dates: null,
  vol_shift: 0,
  vol_shift_by_expiry: {},
  spot_override: null,
  include_realized: true,
  model_legs: [],
}

describe('the hand-over', () => {
  it('keys by group, never stands one group’s data in for another’s, and drops the old group', async () => {
    const { client, wrapper } = harness()
    const { result } = renderHook(
      () => {
        const trades = useTrades()
        const graph = useRiskGraph(request, true)
        useGroupHandover()
        return {
          trades,
          graph,
          ready: useGroupReady(),
          group: useAppStore((s) => s.group),
          set: useSetUnderlying(),
        }
      },
      { wrapper },
    )
    await waitFor(() => expect(result.current.graph.data).toBeDefined())
    expect(result.current.ready).toBe(true)
    useAppStore.getState().setSelected(['oct-strangle-2026-08-24'])

    await act(() => result.current.set.mutateAsync('ACME'))
    await waitFor(() => expect(result.current.group).toBe('ACME'))
    await waitFor(() => expect(result.current.trades.data?.underlying).toBe('ACME'))
    expect(result.current.graph.data).toBeUndefined()
    expect(client.getQueryData(queryKeys.trades('SPX'))).toBeUndefined()
    expect(useAppStore.getState().parked.SPX?.selected).toEqual(['oct-strangle-2026-08-24'])
  })

  it('adopts the server’s group when it disagrees with the persisted one', async () => {
    useAppStore.getState().adoptGroup('ACME')
    const { wrapper } = harness()
    const { result } = renderHook(
      () => {
        useGroupHandover()
        return { ready: useGroupReady(), group: useAppStore((s) => s.group) }
      },
      { wrapper },
    )
    expect(result.current.ready).toBe(false)
    await waitFor(() => expect(result.current).toEqual({ ready: true, group: 'SPX' }))
  })

  it('leaves everything alone when the switch is refused', async () => {
    const { wrapper } = harness()
    const { result } = renderHook(() => useSetUnderlying(), { wrapper })
    await act(() => result.current.mutateAsync('ZZZZ').catch(() => undefined))
    expect(useAppStore.getState().group).toBe('SPX')
  })
})
