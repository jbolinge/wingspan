import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderHook, waitFor } from '@testing-library/react'
import type { ReactNode } from 'react'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { makeTimeTravel } from '../test/factories'
import { resetAppStore } from '../test/utils'
import { useAppStore } from '../store/appStore'
import { mockSnapshot } from './mock'
import { useGraphDatePrune } from './queries'

const h = vi.hoisted(() => ({ live: true }))

vi.mock('./client', async (importOriginal) => {
  const actual = await importOriginal<typeof import('./client')>()
  return {
    ...actual,
    call: vi.fn(async (command: string) => {
      if (command === 'time_travel') return makeTimeTravel({ live: h.live })
      if (command === 'market_snapshot') return mockSnapshot()
      throw new Error(`unexpected ${command}`)
    }),
  }
})

function run() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  const wrapper = ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={client}>{children}</QueryClientProvider>
  )
  return renderHook(() => useGraphDatePrune(), { wrapper })
}

beforeEach(() => {
  resetAppStore()
  const graph = useAppStore.getState().graph
  useAppStore.setState({ graph: { ...graph, whatIf: { ...graph.whatIf, date: '2020-01-01' } } })
})

describe('useGraphDatePrune gating', () => {
  it('prunes a stale persisted date while live', async () => {
    h.live = true
    run()
    await waitFor(() => expect(useAppStore.getState().graph.whatIf.date).toBeNull())
  })

  it('keeps persisted dates while travelling', async () => {
    h.live = false
    run()
    // Let both queries land, then check nothing was deleted.
    await new Promise((resolve) => setTimeout(resolve, 100))
    expect(useAppStore.getState().graph.whatIf.date).toBe('2020-01-01')
  })
})
