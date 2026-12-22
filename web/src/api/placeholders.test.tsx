/** Placeholder data never crosses underlying groups: another symbol's curves are
 *  on another price axis. The new group's answers are held back here, since a
 *  placeholder shows only while they are pending. */

import { QueryClientProvider } from '@tanstack/react-query'
import { act, renderHook, waitFor } from '@testing-library/react'
import type { ReactNode } from 'react'
import { beforeEach, expect, it, vi } from 'vitest'
import { useAppStore } from '../store/appStore'
import { createTestQueryClient, resetAppStore } from '../test/utils'
import { call } from './client'
import { queryKeys, useRiskGraph, useWhatIf } from './queries'
import type { ModelLeg, RiskGraphRequest, UnderlyingsResponse, WhatIfRequest } from './types'

vi.mock('./client', async (importOriginal) => ({
  ...(await importOriginal<typeof import('./client')>()),
  call: vi.fn(),
}))

const LEG: ModelLeg = {
  underlying: 'SPX',
  root: 'SPX',
  expiry: '2099-01-15',
  settlement: 'am',
  strike: 7500,
  right: 'put',
  multiplier: 100,
  qty: 1,
} as unknown as ModelLeg

const graph = (points: number): RiskGraphRequest => ({
  trade_ids: [],
  price_range: null,
  points,
  dates: null,
  vol_shift: 0,
  vol_shift_by_expiry: {},
  spot_override: null,
  include_realized: true,
  model_legs: [LEG],
})
const whatIf = (price: number): WhatIfRequest =>
  ({ trade_ids: [], price, date: '2098-12-01', model_legs: [LEG] }) as unknown as WhatIfRequest

const underlyings = (active: string): UnderlyingsResponse => ({
  active,
  products: [active],
  note: null,
  underlyings: [],
  recent: [],
})

/** Answers are held back while true. */
let held = false
beforeEach(() => {
  resetAppStore()
  held = false
  vi.mocked(call).mockImplementation(async (command) => {
    if (held) return new Promise<never>(() => {})
    if (command === 'underlyings') return underlyings('SPX')
    return { answered: 'SPX' }
  })
})

const useWholeGraph = (step: number) => useRiskGraph(graph(21 + step), true)
const useGraphWindow = (step: number) =>
  useRiskGraph({ ...graph(21), price_range: { min: 7000 + step, max: 8000 } }, true, true)
const useTheWhatIf = (step: number) => useWhatIf(whatIf(7500 + step), true)

const hooks = {
  'the whole graph': useWholeGraph,
  'a window of the graph': useGraphWindow,
  'the what-if': useTheWhatIf,
}

it.each(Object.entries(hooks))('%s keeps its own group’s last answer only', async (_name, useHook) => {
  const client = createTestQueryClient()
  client.setDefaultOptions({ queries: { retry: false, gcTime: 60_000, staleTime: 60_000 } })
  client.setQueryData(queryKeys.underlyings, underlyings('SPX'))
  const wrapper = ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={client}>{children}</QueryClientProvider>
  )
  const { result, rerender } = renderHook(({ step }) => useHook(step), {
    wrapper,
    initialProps: { step: 0 },
  })
  await waitFor(() => expect(result.current.data).toEqual({ answered: 'SPX' }))

  // The same group: the last answer stands in for the next one.
  held = true
  rerender({ step: 1 })
  expect(result.current).toMatchObject({ isPlaceholderData: true, data: { answered: 'SPX' } })

  // The very same request on another group, pending: nothing does.
  act(() => {
    client.setQueryData(queryKeys.underlyings, underlyings('ACME'))
    useAppStore.getState().adoptGroup('ACME')
  })
  await waitFor(() => expect(result.current.fetchStatus).toBe('fetching'))
  expect(vi.mocked(call).mock.calls.length).toBeGreaterThanOrEqual(3)
  expect(result.current.data).toBeUndefined()
})
