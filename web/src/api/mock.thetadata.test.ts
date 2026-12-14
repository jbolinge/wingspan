import { afterEach, describe, expect, it } from 'vitest'
import { MOCK_TODAY, mockExpirations, mockOptionChain, mockRequest, mockSnapshot, setMockGreeksMode } from './mock'
import type { OptionChainResponse, PortfolioStats, TradesResponse } from './types'
import { SPOT_SOURCES } from './types'

afterEach(() => setMockGreeksMode('computed'))

const ALL_COMPUTED = { delta: 'computed', gamma: 'computed', theta: 'computed', vega: 'computed' }
const STANDARD = { delta: 'thetadata', gamma: 'computed', theta: 'thetadata', vega: 'thetadata' }

describe('SPOT_SOURCES roster', () => {
  it('has seven sources, Theta Data first', () => {
    expect(SPOT_SOURCES).toHaveLength(7)
    expect(SPOT_SOURCES[0]).toBe('thetadata')
  })
})

function chain(): OptionChainResponse {
  const e = mockExpirations(MOCK_TODAY)[0]!
  return mockOptionChain({ expiry: e.expiry, root: e.root })
}

describe('mock greeks mode', () => {
  it('defaults to every greek computed, the demo and every screenshot', () => {
    expect(mockSnapshot().greeks_mode).toBe('computed')
    const trades = mockRequest('/trades') as TradesResponse
    expect(trades.portfolio_all.greeks_source).toEqual(ALL_COMPUTED)
    for (const trade of trades.trades) {
      expect(trade.greeks_source).toEqual(ALL_COMPUTED)
      for (const leg of trade.legs) expect(leg.greeks_source).toEqual(ALL_COMPUTED)
    }
    const c = chain()
    expect(c.greeks_source).toEqual(ALL_COMPUTED)
    for (const row of c.rows) {
      for (const side of [row.call, row.put]) {
        if (side) expect(side.greeks_source).toEqual(side.greeks === null ? null : ALL_COMPUTED)
      }
    }
    expect(mockSnapshot().spot_source).toBe('yfinance')
  })

  it('thetadata mode flags delta/theta/vega as the provider and gamma as computed', () => {
    setMockGreeksMode('thetadata')
    const snap = mockSnapshot()
    expect(snap.greeks_mode).toBe('thetadata')
    expect(snap.spot_source).toBe('thetadata')
    expect(snap.option_source).toBe('thetadata')
    expect(snap.degraded).toEqual([])
    const trades = mockRequest('/trades') as TradesResponse
    expect(trades.portfolio_all.greeks_source).toEqual(STANDARD)
    expect(trades.trades[0]!.greeks_source).toEqual(STANDARD)
    expect(trades.trades[0]!.legs[0]!.greeks_source).toEqual(STANDARD)
    expect(trades.trades[0]!.legs[0]!.quote_source).toBe('thetadata')
    const stats = mockRequest('/portfolio?ids=') as PortfolioStats
    expect(stats.greeks_source).toEqual(ALL_COMPUTED)
    expect(chain().greeks_source).toEqual(STANDARD)
  })

  it('does not change a single number, only the labels', () => {
    const before = mockRequest('/trades') as TradesResponse
    setMockGreeksMode('thetadata')
    const after = mockRequest('/trades') as TradesResponse
    expect(after.portfolio_all.greeks).toEqual(before.portfolio_all.greeks)
    expect(after.portfolio_all.weighted_vega).toEqual(before.portfolio_all.weighted_vega)
  })
})
