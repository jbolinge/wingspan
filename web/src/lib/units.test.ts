import { describe, expect, it } from 'vitest'
import { mockSnapshot } from '../api/mock'
import type { Trade } from '../api/types'
import { parseShareFee, shareFeeText } from './accountFees'
import { selectionKey } from './lines'
import { closingLines, closingUnits, modelNetCost, positionUnits, toModelUnits, unitLevel, unitNoun } from './model'

const trade = (id: string, held: [string, number][]): Trade =>
  ({ id, units: held.map(([underlying, qty]) => ({ underlying, qty })) }) as unknown as Trade

const trades = [
  trade('a', [
    ['XSP', 10],
    ['SPX', 3],
  ]),
  trade('b', [['SPX', -3]]),
  { id: 'c' } as unknown as Trade,
]

describe('units', () => {
  it('net across the counted trades and close in product order', () => {
    expect([...positionUnits(trades, ['a', 'b', 'c'])]).toEqual([['XSP', 10]])
    expect(closingUnits(trades, ['a'])).toEqual([
      { underlying: 'SPX', qty: -3 },
      { underlying: 'XSP', qty: -10 },
    ])
    expect(
      toModelUnits([
        { underlying: 'XSP', qty: 1 },
        { underlying: 'SPX', qty: 2 },
      ]).map((u) => u.underlying),
    ).toEqual(['SPX', 'XSP'])
  })

  it('take a product’s own level, else the spot over the ratio', () => {
    const snapshot = mockSnapshot()
    expect(unitLevel(snapshot, 'XSP')).toBe(snapshot.product_spots![0]!.last)
    expect(unitLevel({ ...snapshot, product_spots: [] }, 'XSP')).toBe(snapshot.spot!.last / 10)
    expect(unitLevel(snapshot, 'ACME')).toBeNull()
    expect(unitLevel(undefined, 'SPX')).toBeNull()
  })

  it('cost one per point, and hold the total back without a mark', () => {
    const units = [{ underlying: 'ACME', qty: 100 }]
    expect(modelNetCost([], new Map(), units, new Map([['ACME', 343.5]]))).toBe(34350)
    expect(modelNetCost([], new Map(), units)).toBeNull()
  })

  it('are worded per kind', () => {
    expect([unitNoun('AAPL', 1), unitNoun('AAPL', -2), unitNoun('XSP', 5)]).toEqual(['share', 'shares', 'units'])
    expect(closingLines([], [{ underlying: 'AAPL', qty: -100 }])).toEqual(['Shares: −100 AAPL'])
    expect(closingLines([], [{ underlying: 'SPX', qty: 5 }])).toEqual(['Units: +5 SPX'])
  })

  it('change the selection key only when present', () => {
    const bare = { trade_ids: ['a'], model_legs: [] }
    expect(selectionKey(bare)).toBe('{"trade_ids":["a"],"model_legs":[]}')
    expect(selectionKey({ ...bare, model_units: [{ underlying: 'SPX', qty: 1 }] })).not.toBe(selectionKey(bare))
  })

  it('take a per-share fee of up to 4 decimals and 1 dollar', () => {
    expect(parseShareFee('0.005')).toEqual({ ok: true, value: 0.005 })
    expect(parseShareFee('1.01').ok).toBe(false)
    expect(parseShareFee('0.00001').ok).toBe(false)
    expect([0, 0.005, 0.0125, 0.5].map(shareFeeText)).toEqual(['0.00', '0.005', '0.0125', '0.50'])
  })
})
