import { beforeEach, describe, expect, it } from 'vitest'
import type { OptionContract } from '../api/types'
import { resetAppStore } from '../test/utils'
import { AUTO_EXPIRY, DEFAULT_GRAPH, STORE_KEY, parkedModelGroups, useAppStore } from './appStore'

const state = () => useAppStore.getState()

const contract = (underlying: string, strike: number, expiry = '2026-12-18'): OptionContract => ({
  underlying,
  root: underlying,
  expiry,
  settlement: 'pm',
  strike,
  right: 'put',
  multiplier: 100,
  osi: `${underlying}${strike}`,
  tos_code: `${underlying}${expiry.slice(2).replaceAll('-', '')}P${strike}`,
})

beforeEach(() => resetAppStore())

describe('adoptGroup', () => {
  it('parks one group’s selection, model and price settings and restores them', () => {
    state().setSelected(['a'])
    state().toggleExpanded('a')
    state().setModelQty(contract('XSP', 650), 2)
    state().setModelUnderlying('XSP')
    state().setModelExpiry('2026-12-18|XSP')
    state().patchGraph({ xZoom: 2, spotOverride: 7700, points: 121, dates: ['today'] })

    state().adoptGroup('ACME')
    expect(state().group).toBe('ACME')
    expect(state().selected).toEqual([])
    expect(state().expanded).toEqual([])
    expect(state().model).toMatchObject({ legs: [], underlying: 'ACME', expiry: AUTO_EXPIRY })
    expect(state().graph).toMatchObject({ xZoom: 1, spotOverride: null, dates: null, points: 121 })
    expect(parkedModelGroups(state().parked)).toEqual(['SPX'])

    state().setModelQty(contract('ACME', 175), -1)
    state().adoptGroup('SPX')
    expect(state().selected).toEqual(['a'])
    expect(state().expanded).toEqual(['a'])
    expect(state().model).toMatchObject({ underlying: 'XSP', expiry: '2026-12-18|XSP' })
    expect(state().model.legs.map((l) => l.qty)).toEqual([2])
    expect(state().graph).toMatchObject({ xZoom: 2, spotOverride: 7700, dates: ['today'] })
    expect(Object.keys(state().parked)).toEqual(['ACME'])
  })

  it('refuses a product of another group', () => {
    state().adoptGroup('ACME')
    state().setModelUnderlying('XSP')
    expect(state().model.underlying).toBe('ACME')
  })

  it('prunes expired legs in parked groups too', () => {
    state().setModelQty(contract('SPX', 7000, '2026-09-01'), 1)
    state().setModelQty(contract('SPX', 7100), 1)
    state().adoptGroup('ACME')
    state().pruneExpiredModel('2026-09-02')
    expect(state().parked.SPX?.legs.map((l) => l.contract.strike)).toEqual([7100])
  })
})

describe('persistence, version 5', () => {
  const load = async (blob: unknown): Promise<void> => {
    localStorage.setItem(STORE_KEY, JSON.stringify(blob))
    await useAppStore.persist.rehydrate()
  }

  it('reads an older blob as group SPX and gives its XSP chain its own section', async () => {
    await load({
      state: {
        selected: ['a'],
        model: { legs: [{ contract: contract('XSP', 650), qty: 1 }], underlying: 'XSP', expiry: '2026-12-18|SPXW' },
      },
      version: 4,
    })
    expect(state()).toMatchObject({ group: 'SPX', parked: {}, selected: ['a'] })
    expect(state().model).toMatchObject({ underlying: 'XSP', expiry: '2026-12-18|XSP' })
  })

  it('leaves an SPX chain’s section alone', async () => {
    await load({ state: { model: { underlying: 'SPX', expiry: '2026-12-18|SPXW' } }, version: 4 })
    expect(state().model.expiry).toBe('2026-12-18|SPXW')
  })

  it('round-trips the group and what is parked, dropping what is not valid', async () => {
    await load({
      state: {
        group: 'ACME',
        model: { legs: [], underlying: 'XSP' },
        parked: {
          SPX: { legs: [{ contract: contract('SPX', 7000), qty: 0 }], underlying: 'ACME', graph: { xZoom: 3 } },
          ACME: { legs: [] },
          'not a symbol': { legs: [] },
        },
      },
      version: 5,
    })
    expect(state().group).toBe('ACME')
    // A product of another group reads as the group itself.
    expect(state().model.underlying).toBe('ACME')
    expect(Object.keys(state().parked)).toEqual(['SPX'])
    expect(state().parked.SPX).toMatchObject({ legs: [], underlying: 'SPX', selected: [], expiry: AUTO_EXPIRY })
    expect(state().parked.SPX?.graph).toMatchObject({ xZoom: 3, yLock: DEFAULT_GRAPH.yLock })
  })
})
