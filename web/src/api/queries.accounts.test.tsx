import { QueryClientProvider } from '@tanstack/react-query'
import { act, renderHook, waitFor } from '@testing-library/react'
import type { ReactNode } from 'react'
import { beforeEach, describe, expect, it } from 'vitest'
import { createTestQueryClient, resetAppStore } from '../test/utils'
import { setMockMode } from './client'
import { resetMockTradeSource } from './mock'
import {
  useAccounts,
  useActiveAccount,
  useCommitModel,
  useCommitPreview,
  useCreateAccount,
  useDeleteAccount,
  useSelectAccount,
  useTradeSource,
} from './queries'
import type { CommitModelRequest } from './types'

const REQUEST: CommitModelRequest = {
  legs: [
    {
      contract: {
        underlying: 'SPX',
        root: 'SPXW',
        expiry: '2026-10-16',
        settlement: 'pm',
        strike: 7500,
        right: 'put',
        multiplier: 100,
      },
      qty: 1,
      price: 10,
    },
  ],
  trade_ids: [],
  new_trade_name: 'Fly',
  dry_run: false,
}

function setup() {
  setMockMode('forced')
  const client = createTestQueryClient()
  const wrapper = ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={client}>{children}</QueryClientProvider>
  )
  return { client, wrapper }
}

beforeEach(() => {
  resetAppStore()
  resetMockTradeSource()
})

describe('account hooks', () => {
  it('useActiveAccount is writable only for a model account', async () => {
    const { wrapper } = setup()
    const { result } = renderHook(
      () => ({ active: useActiveAccount(), create: useCreateAccount() }),
      { wrapper },
    )
    await waitFor(() => expect(result.current.active.isLoading).toBe(false))
    expect(result.current.active.writable).toBe(false)

    await act(() => result.current.create.mutateAsync({ name: 'Lab' }))
    await waitFor(() => expect(result.current.active.writable).toBe(true))
    expect(result.current.active.account?.name).toBe('Lab')
  })

  it('a real commit refetches the book; a dry run does not', async () => {
    const { wrapper } = setup()
    const { result } = renderHook(
      () => ({ create: useCreateAccount(), commit: useCommitModel(), source: useTradeSource() }),
      { wrapper },
    )
    await act(() => result.current.create.mutateAsync({ name: 'Lab' }))
    await waitFor(() => expect(result.current.source.data?.account?.id).toBe('lab'))
    expect(result.current.source.data?.open_trades).toBe(0)

    await act(() => result.current.commit.mutateAsync({ ...REQUEST, dry_run: true }))
    expect(result.current.source.data?.open_trades).toBe(0)

    const done = await act(() => result.current.commit.mutateAsync(REQUEST))
    expect(done.committed).toBe(true)
    await waitFor(() => expect(result.current.source.data?.open_trades).toBe(1))
  })

  it('useCommitPreview always dry-runs and waits for a request', async () => {
    const { wrapper } = setup()
    const { result, rerender } = renderHook(
      ({ ready }: { ready: boolean }) => ({
        create: useCreateAccount(),
        preview: useCommitPreview(ready ? REQUEST : null),
      }),
      { wrapper, initialProps: { ready: false } },
    )
    expect(result.current.preview.fetchStatus).toBe('idle')
    await act(() => result.current.create.mutateAsync({ name: 'Lab' }))
    rerender({ ready: true })
    await waitFor(() => expect(result.current.preview.data?.committed).toBe(false))
    expect(result.current.preview.data?.rows_added).toBe(1)

    const held = renderHook(() => useCommitPreview(null), { wrapper })
    expect(held.result.current.fetchStatus).toBe('idle')
  })

  it('useSelectAccount switches back to a listed account', async () => {
    const { wrapper } = setup()
    const { result } = renderHook(
      () => ({ create: useCreateAccount(), select: useSelectAccount(), accounts: useAccounts() }),
      { wrapper },
    )
    await act(() => result.current.create.mutateAsync({ name: 'A', select: false }))
    await waitFor(() => expect(result.current.accounts.data?.active_id).toBeNull())
    const data = await act(() => result.current.select.mutateAsync('a'))
    expect(data.account?.id).toBe('a')
  })

  it('useDeleteAccount adopts the answer like Clear: the book and the menu follow', async () => {
    const { wrapper } = setup()
    const { result } = renderHook(
      () => ({
        create: useCreateAccount(),
        remove: useDeleteAccount(),
        accounts: useAccounts(),
        source: useTradeSource(),
      }),
      { wrapper },
    )
    await act(() => result.current.create.mutateAsync({ name: 'Lab' }))
    await waitFor(() => expect(result.current.source.data?.account?.id).toBe('lab'))
    await waitFor(() => expect(result.current.accounts.data?.active_id).toBe('lab'))

    const data = await act(() => result.current.remove.mutateAsync('lab'))
    expect(data.deleted).toEqual({ id: 'lab', name: 'Lab' })
    // The DTO the delete answered is what the app shows — no other account.
    await waitFor(() => expect(result.current.source.data?.account ?? null).toBeNull())
    expect(result.current.source.data?.kind).toBe('demo')
    await waitFor(() => expect(result.current.accounts.data?.accounts.some((a) => a.id === 'lab')).toBe(false))
    expect(result.current.accounts.data?.active_id).toBeNull()
  })
})
