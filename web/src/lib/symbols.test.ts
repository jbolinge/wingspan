import { describe, expect, it } from 'vitest'
import { groupOf, isIndexSymbol, normalizeSymbol, productsOf, underlyingOfRoot } from './symbols'
import { priceDp, priceSteps } from './steps'
import { setupDisabledReason } from './setups'
import { chainUnits, greekUnits, legGreekUnits, priceUnit } from '../components/units'

describe('normalizeSymbol', () => {
  it.each([
    [' acme ', 'ACME', 'ACME'],
    ['$spx', 'SPX', 'SPX'],
    ['^SPXW', 'SPX', 'SPX'],
    ['xsp', 'XSP', 'SPX'],
    ['NDXP', 'NDX', 'NDX'],
    ['brk.b', 'BRKB', 'BRKB'],
    ['BRK/B', 'BRKB', 'BRKB'],
    ['BRK-B', 'BRKB', 'BRKB'],
    ['ES', 'ES', 'ES'],
  ])('%s is %s in group %s', (raw, symbol, group) => {
    expect(normalizeSymbol(raw)).toEqual({ ok: true, symbol, group })
  })

  it('refuses with the server’s sentences', () => {
    expect(normalizeSymbol('VIX')).toEqual({
      ok: false,
      error: 'VIX options are not supported: their settlement rules differ from what Wingspan models',
    })
    const futures = 'MES is a futures symbol; Wingspan models stock and index options'
    expect(normalizeSymbol('mes')).toEqual({ ok: false, error: futures })
    expect(normalizeSymbol('/MES')).toEqual({ ok: false, error: futures })
    expect(normalizeSymbol('AAPL1')).toEqual({
      ok: false,
      error: '"AAPL1" is not a symbol: use 1 to 6 letters, like AAPL',
    })
    expect(normalizeSymbol('')).toMatchObject({ ok: false })
  })

  it('knows groups, products, roots and indexes', () => {
    expect([groupOf('XSP'), groupOf('ACME')]).toEqual(['SPX', 'ACME'])
    expect([productsOf('SPX'), productsOf('ACME')]).toEqual([['SPX', 'XSP'], ['ACME']])
    expect(['SPXW', 'NDXP', 'RUTW', 'XSP'].map(underlyingOfRoot)).toEqual(['SPX', 'NDX', 'RUT', 'XSP'])
    expect([isIndexSymbol('RUT'), isIndexSymbol('ACME')]).toEqual([true, false])
  })
})

describe('steps and decimals by the size of the price', () => {
  it('keeps SPX as it was and fines the steps down for small prices', () => {
    expect(priceSteps(7750)).toEqual({ range: 25, spot: 5, whatIf: 1 })
    expect(priceSteps(undefined)).toEqual(priceSteps(7750))
    expect(priceSteps(187.5)).toEqual({ range: 1, spot: 1, whatIf: 0.5 })
    expect(priceSteps(42)).toEqual({ range: 0.5, spot: 0.25, whatIf: 0.1 })
    expect([priceDp(7750), priceDp(187.5), priceDp(42)]).toEqual([0, 1, 2])
  })
})

describe('units by symbol', () => {
  it('speaks of points for an index and dollars for a stock', () => {
    expect([priceUnit('SPX'), priceUnit('NDX'), priceUnit('ACME')]).toEqual(['SPX pts', 'NDX pts', '$'])
    expect(greekUnits('ACME').delta).toMatch(/per \$1 move in ACME/)
    expect(legGreekUnits('ACME').delta).toMatch(/in dollars, per \$1 move in ACME/)
    expect(legGreekUnits('ACME').delta).not.toMatch(/SPX|XSP/)
    expect(chainUnits('ACME').bid).toMatch(/in dollars/)
    expect(chainUnits('ACME').delta).not.toMatch(/SPX/)
  })

  it('gates the setups to group SPX', () => {
    expect(setupDisabledReason('SPX')).toBeNull()
    expect(setupDisabledReason('ACME')).toBe('This plan is defined for SPX')
  })
})
