import { screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ApiError, call } from '../api/client'
import { mockRequest, resetMockTradeSource } from '../api/mock'
import type { Account, AccountsResponse } from '../api/types'
import { renderWithClient, resetAppStore } from '../test/utils'
import { DeleteAccountDialog } from './DeleteAccountDialog'

vi.mock('../api/client', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api/client')>()
  return { ...actual, call: vi.fn(actual.call) }
})

beforeEach(() => {
  resetAppStore()
  resetMockTradeSource()
})
afterEach(async () => {
  const actual = await vi.importActual<typeof import('../api/client')>('../api/client')
  vi.mocked(call).mockImplementation(actual.call)
  vi.mocked(call).mockClear()
})

function lab(): Account {
  mockRequest('/accounts', { method: 'POST', body: JSON.stringify({ name: 'Lab', select: false }) })
  const row = (mockRequest('/accounts') as AccountsResponse).accounts.find((a) => a.id === 'lab')
  if (!row) throw new Error('no Lab')
  return row
}

describe('DeleteAccountDialog', () => {
  it('names the file it removes and sends the id, nothing else', async () => {
    const account = lab()
    const onClose = vi.fn()
    const user = userEvent.setup()
    renderWithClient(<DeleteAccountDialog account={account} onClose={onClose} />)
    const dialog = screen.getByRole('dialog', { name: 'Delete account — Lab' })
    expect(dialog).toHaveAccessibleDescription(/Its trades are deleted permanently, and this cannot be undone/)
    expect(dialog).toHaveTextContent('accounts/lab.csv')
    await user.click(within(dialog).getByRole('button', { name: 'Delete account' }))
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1))
    const sent = vi.mocked(call).mock.calls.filter(([command]) => command === 'delete_account')
    expect(sent).toEqual([['delete_account', { request: { id: 'lab' } }]])
  })

  it('cannot be dismissed while the delete is in flight, and says it is deleting', async () => {
    const account = lab()
    const actual = await vi.importActual<typeof import('../api/client')>('../api/client')
    let release: () => void = () => undefined
    vi.mocked(call).mockImplementation((command, args, signal) => {
      if (command === 'delete_account') {
        return new Promise((resolve, reject) => {
          release = () => void actual.call(command, args, signal).then(resolve, reject)
        })
      }
      return actual.call(command, args, signal)
    })
    const onClose = vi.fn()
    const user = userEvent.setup()
    renderWithClient(<DeleteAccountDialog account={account} onClose={onClose} />)
    await user.click(screen.getByRole('button', { name: 'Delete account' }))
    expect(await screen.findByRole('button', { name: 'Deleting…' })).toBeDisabled()
    expect(screen.getByRole('button', { name: 'Cancel' })).toBeDisabled()
    await user.keyboard('{Escape}')
    expect(onClose).not.toHaveBeenCalled()
    release()
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1))
  })

  // The one model row the server refuses: its file is `[trades] csv_path`.
  // The menu offers Delete on every model row, so the refusal's sentence —
  // what to change first — must reach the trader, and the dialog stays up.
  it('shows a refusal in its own words and stays open', async () => {
    const account = lab()
    const detail =
      'lab.csv is the trade file the configuration names ([trades] csv_path); point that elsewhere before deleting the account'
    vi.mocked(call).mockImplementation((command) =>
      command === 'delete_account'
        ? Promise.reject(
            new ApiError('Unprocessable Entity', 422, {
              title: 'Unprocessable Entity',
              status: 422,
              detail,
              type: 'https://wingspan.invalid/problems/account-read-only',
            }),
          )
        : Promise.resolve(undefined),
    )
    const onClose = vi.fn()
    const user = userEvent.setup()
    renderWithClient(<DeleteAccountDialog account={account} onClose={onClose} />)
    await user.click(screen.getByRole('button', { name: 'Delete account' }))
    const dialog = screen.getByRole('dialog', { name: 'Delete account — Lab' })
    await waitFor(() => expect(dialog).toHaveTextContent(`Could not delete the account: ${detail}`))
    expect(onClose).not.toHaveBeenCalled()
    await user.click(within(dialog).getByRole('button', { name: 'Cancel' }))
    expect(onClose).toHaveBeenCalledTimes(1)
  })
})
