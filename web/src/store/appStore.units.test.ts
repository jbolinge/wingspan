import { beforeEach, describe, expect, it } from 'vitest'
import { resetAppStore } from '../test/utils'
import { MAX_MODEL_UNITS, parkedModelGroups, STORE_KEY, useAppStore } from './appStore'

const store = () => useAppStore.getState()
const units = () => store().model.units

beforeEach(() => resetAppStore())

describe('modeled units', () => {
  it('are rounded, clamped, kept in product order and removed by 0', () => {
    store().setModelUnits('XSP', 10.4)
    store().setModelUnits('SPX', 1e9)
    expect(units()).toEqual([
      { underlying: 'SPX', qty: MAX_MODEL_UNITS },
      { underlying: 'XSP', qty: 10 },
    ])
    store().setModelUnits('SPX', 0)
    store().setModelUnits('ACME', 5)
    expect(units()).toEqual([{ underlying: 'XSP', qty: 10 }])
  })

  it('are replaced by setModel, emptied by a setup fit and by Clear', () => {
    store().setModel([], [
      { underlying: 'SPX', qty: 3 },
      { underlying: 'SPX', qty: -1 },
    ])
    expect(units()).toEqual([{ underlying: 'SPX', qty: 2 }])
    store().setModelLegs([])
    expect(units()).toEqual([])
    store().setModelUnits('SPX', 1)
    store().clearModel()
    expect(units()).toEqual([])
  })

  it('are parked per group and mark the group as modeled', () => {
    store().setModelUnits('SPX', 5)
    store().adoptGroup('ACME')
    expect(units()).toEqual([])
    expect(parkedModelGroups(store().parked)).toEqual(['SPX'])
    store().adoptGroup('SPX')
    expect(units()).toEqual([{ underlying: 'SPX', qty: 5 }])
  })

  it('are backfilled and re-validated from a persisted blob', async () => {
    localStorage.setItem(
      STORE_KEY,
      JSON.stringify({
        version: 5,
        state: {
          group: 'SPX',
          model: {
            legs: [],
            units: [
              { underlying: 'ACME', qty: 1 },
              { underlying: 'SPX', qty: '2' },
              { underlying: 'XSP', qty: 0 },
            ],
          },
          parked: { ACME: { legs: [] } },
        },
      }),
    )
    await useAppStore.persist.rehydrate()
    expect(units()).toEqual([{ underlying: 'SPX', qty: 2 }])
    expect(store().parked.ACME?.units).toEqual([])
  })
})
