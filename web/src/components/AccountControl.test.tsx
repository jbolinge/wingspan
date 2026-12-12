import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it } from 'vitest'
import { setMockMode } from '../api/client'
import { mockRequest, resetMockTradeSource, seedMockAccountTrade } from '../api/mock'
import { queryKeys } from '../api/queries'
import type { TradeSourceResponse } from '../api/types'
import { resetFirstRunPrompt } from '../lib/firstRun'
import { resetPickedFile, usePickedFile } from '../lib/pickedFile'
import { useUiSignals } from '../lib/uiSignals'
import { renderWithClient, resetAppStore } from '../test/utils'
import { AccountControl } from './AccountControl'

const EMPTY: TradeSourceResponse = {
  kind: 'empty',
  label: null,
  tab: null,
  path: null,
  open_trades: 0,
  closed_trades: 0,
  legs: 0,
  rows_skipped: 0,
  chosen_at: null,
  fetched_at: null,
  stale: false,
  detail: null,
  auto_refresh_secs: null,
  recent: [],
}

const SHEET: TradeSourceResponse = {
  kind: 'sheet',
  label: 'docs.google.com/…/1AbCdE…abcd · Legs',
  tab: 'Legs',
  path: null,
  open_trades: 6,
  closed_trades: 2,
  legs: 20,
  rows_skipped: 0,
  chosen_at: '2026-09-01T00:00:00Z',
  fetched_at: '2026-09-01T00:00:00Z',
  stale: false,
  detail: null,
  auto_refresh_secs: null,
  recent: [],
}

const CSV: TradeSourceResponse = {
  kind: 'csv',
  label: '/home/trader/Trades/legs.csv',
  tab: null,
  path: '/home/trader/Trades/legs.csv',
  open_trades: 3,
  closed_trades: 1,
  legs: 8,
  rows_skipped: 0,
  chosen_at: '2026-09-01T00:00:00Z',
  fetched_at: '2026-09-01T00:00:00Z',
  stale: false,
  detail: null,
  auto_refresh_secs: null,
  recent: [],
}

beforeEach(() => {
  resetAppStore()
  resetMockTradeSource()
  resetFirstRunPrompt()
  resetPickedFile()
  useUiSignals.setState({ last: null })
})

describe('AccountControl', () => {
  it('shows the demo book by default (nothing imported yet, in the mock)', async () => {
    renderWithClient(<AccountControl />)
    expect(
      await screen.findByRole('button', { name: 'Account: demo book' }),
    ).toBeInTheDocument()
  })

  it('shows the already-masked label for a sheet, unchanged', async () => {
    const { client } = renderWithClient(<AccountControl />)
    await screen.findByRole('button', { name: 'Account: demo book' })

    act(() => client.setQueryData(queryKeys.tradeSource, SHEET))

    expect(
      await screen.findByRole('button', { name: `Account: ${SHEET.label}` }),
    ).toBeInTheDocument()
  })

  it('shows the basename of a CSV path', async () => {
    const { client } = renderWithClient(<AccountControl />)
    await screen.findByRole('button', { name: 'Account: demo book' })

    act(() => client.setQueryData(queryKeys.tradeSource, CSV))

    expect(
      await screen.findByRole('button', { name: 'Account: legs.csv' }),
    ).toBeInTheDocument()
  })

  // A deployer's `[trades] sheet_url` answers `kind: "config"`, not
  // `"sheet"` — and a deployer's `[trades] csv_path` answers the same
  // `"config"`. Only `path` tells the two apart, which is why the label is
  // chosen on `path`: reading `kind === 'sheet'` sent a configured sheet
  // down the file branch, where `basename` chopped the masked label at its
  // last slash and the button read "1AbCdE…abcd · Legs".
  it('shows a configured sheet as a sheet, not as a chopped path', async () => {
    const { client } = renderWithClient(<AccountControl />)
    await screen.findByRole('button', { name: 'Account: demo book' })

    act(() => client.setQueryData(queryKeys.tradeSource, { ...SHEET, kind: 'config' }))

    const button = await screen.findByRole('button', { name: `Account: ${SHEET.label}` })
    expect(button).toHaveAttribute(
      'title',
      expect.stringContaining('Google Sheet set in the config file'),
    )
  })

  it('shows a configured CSV as a file, with the config-file wording', async () => {
    const { client } = renderWithClient(<AccountControl />)
    await screen.findByRole('button', { name: 'Account: demo book' })

    act(() => client.setQueryData(queryKeys.tradeSource, { ...CSV, kind: 'config' }))

    const button = await screen.findByRole('button', { name: 'Account: legs.csv' })
    expect(button).toHaveAttribute(
      'title',
      expect.stringContaining('CSV file set in the config file'),
    )
  })

  it('shows none, with "import trades…" as the visible text, when nothing is imported', async () => {
    const { client } = renderWithClient(<AccountControl />)
    await screen.findByRole('button', { name: 'Account: demo book' })

    act(() => client.setQueryData(queryKeys.tradeSource, EMPTY))

    const button = await screen.findByRole('button', { name: 'Account: none' })
    expect(button).toHaveTextContent('import trades…')
  })

  it('shows the cached chip only while stale, with the age', async () => {
    const { client } = renderWithClient(<AccountControl />)
    await screen.findByRole('button', { name: 'Account: demo book' })

    act(() => client.setQueryData(queryKeys.tradeSource, SHEET))
    const button = await screen.findByRole('button', { name: `Account: ${SHEET.label}` })
    expect(button).not.toHaveTextContent('cached')

    act(() =>
      client.setQueryData(queryKeys.tradeSource, {
        ...SHEET,
        stale: true,
        fetched_at: new Date(Date.now() - 10_000_000).toISOString(),
      }),
    )
    await waitFor(() => expect(button).toHaveTextContent(/cached · \d/))
  })

  it('omits the age half of the chip when fetched_at cannot be parsed', async () => {
    const { client } = renderWithClient(<AccountControl />)
    await screen.findByRole('button', { name: 'Account: demo book' })

    act(() =>
      client.setQueryData(queryKeys.tradeSource, { ...SHEET, stale: true, fetched_at: null }),
    )

    const button = await screen.findByRole('button', { name: `Account: ${SHEET.label}` })
    expect(button).toHaveTextContent('cached')
    expect(button).not.toHaveTextContent('cached ·')
  })

  it('opens the dialog when the menu bridge emits open-source-dialog', async () => {
    renderWithClient(<AccountControl />)
    await screen.findByRole('button', { name: 'Account: demo book' })
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()

    act(() => useUiSignals.getState().emit('open-source-dialog'))

    expect(await screen.findByRole('dialog', { name: 'Import trades' })).toBeInTheDocument()
  })

  it('reopens the dialog for a CSV pick parked outside React', async () => {
    renderWithClient(<AccountControl />)
    await screen.findByRole('button', { name: 'Account: demo book' })
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()

    act(() => usePickedFile.getState().receive({ kind: 'file', path: '/tmp/legs.csv' }))

    expect(await screen.findByRole('dialog', { name: 'Import trades' })).toBeInTheDocument()
  })

  /**
   * The one time the dialog opens itself: the first successful `trade_source`
   * result of the process reports nothing imported, which is where a fresh
   * desktop install starts. The seeded, never-stale client stands in for
   * that first result landing.
   */
  it('opens the import dialog itself on a first run with nothing imported', async () => {
    setMockMode('forced')
    const client = new QueryClient({
      defaultOptions: {
        queries: { retry: false, staleTime: Infinity, gcTime: 0, refetchOnWindowFocus: false },
      },
    })
    client.setQueryData(queryKeys.tradeSource, EMPTY)

    render(
      <QueryClientProvider client={client}>
        <AccountControl />
      </QueryClientProvider>,
    )

    expect(await screen.findByRole('dialog', { name: 'Import trades' })).toBeInTheDocument()
  })

  /**
   * ...and only once per process: a second mount that still sees nothing
   * imported (a reload of the same install, before anything was chosen) must
   * not pop the dialog again.
   */
  it('does not open itself a second time in the same process', async () => {
    setMockMode('forced')
    const mount = () => {
      const client = new QueryClient({
        defaultOptions: {
          queries: { retry: false, staleTime: Infinity, gcTime: 0, refetchOnWindowFocus: false },
        },
      })
      client.setQueryData(queryKeys.tradeSource, EMPTY)
      return render(
        <QueryClientProvider client={client}>
          <AccountControl />
        </QueryClientProvider>,
      )
    }

    const first = mount()
    await screen.findByRole('dialog', { name: 'Import trades' })
    first.unmount()

    mount()
    await screen.findByRole('button', { name: 'Account: none' })
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
  })

  it('a Clear that empties the book does not reopen the import dialog', async () => {
    const { client } = renderWithClient(<AccountControl />)
    await screen.findByRole('button', { name: 'Account: demo book' })
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()

    act(() => client.setQueryData(queryKeys.tradeSource, EMPTY))

    await screen.findByRole('button', { name: 'Account: none' })
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
  })

  it('reads "account" on the button, not "trades"', async () => {
    renderWithClient(<AccountControl />)
    const button = await screen.findByRole('button', { name: 'Account: demo book' })
    expect(button).toHaveTextContent('account')
    expect(button).not.toHaveTextContent(/^trades/)
  })

  it('tags a model account on the button with its name', async () => {
    const { client } = renderWithClient(<AccountControl />)
    await screen.findByRole('button', { name: 'Account: demo book' })

    act(() =>
      client.setQueryData(queryKeys.tradeSource, {
        ...CSV,
        account: { id: 'iron-fly-lab', name: 'Iron fly lab', kind: 'model', writable: true },
      }),
    )

    const button = await screen.findByRole('button', { name: 'Account: Iron fly lab' })
    expect(button).toHaveTextContent('model')
  })

  it('tags the live sheet "live trades"', async () => {
    const { client } = renderWithClient(<AccountControl />)
    await screen.findByRole('button', { name: 'Account: demo book' })

    act(() =>
      client.setQueryData(queryKeys.tradeSource, {
        ...SHEET,
        account: { id: 'sheet:abc', name: SHEET.label, kind: 'live', writable: false },
      }),
    )

    const button = await screen.findByRole('button', { name: `Account: ${SHEET.label}` })
    expect(button).toHaveTextContent('live trades')
  })

  describe('the account menu', () => {
    beforeEach(() => {
      // A live sheet, then a model account on top of it.
      mockRequest('/trades/source', {
        method: 'PUT',
        body: JSON.stringify({ source: { kind: 'sheet', url: 'docs.google.com/spreadsheets/d/x' } }),
      })
    })

    it('lists accounts with tags, checks the active one and closes on Escape', async () => {
      const user = userEvent.setup()
      renderWithClient(<AccountControl />)
      await user.click(await screen.findByRole('button', { name: /^Account:/ }))

      const menu = await screen.findByRole('menu', { name: 'Accounts' })
      const live = await within(menu).findByRole('menuitemradio', { name: /live trades/ })
      expect(live).toHaveAttribute('aria-checked', 'true')
      expect(within(menu).getByRole('menuitem', { name: 'New account…' })).toBeInTheDocument()
      expect(
        within(menu).getByRole('menuitem', { name: 'Import sheet or CSV…' }),
      ).toBeInTheDocument()

      await user.keyboard('{Escape}')
      expect(screen.queryByRole('menu')).not.toBeInTheDocument()
    })

    it('closes when its own button is clicked again, and an outside click still closes it', async () => {
      const user = userEvent.setup()
      renderWithClient(
        <>
          <AccountControl />
          <button type="button">elsewhere</button>
        </>,
      )
      const button = await screen.findByRole('button', { name: /^Account:/ })
      await user.click(button)
      expect(await screen.findByRole('menu', { name: 'Accounts' })).toBeInTheDocument()
      // mousedown then click on the trigger: one toggle, not close-then-reopen
      await user.click(button)
      expect(screen.queryByRole('menu')).not.toBeInTheDocument()
      expect(button).toHaveAttribute('aria-expanded', 'false')

      await user.click(button)
      expect(await screen.findByRole('menu', { name: 'Accounts' })).toBeInTheDocument()
      await user.click(screen.getByRole('button', { name: 'elsewhere' }))
      expect(screen.queryByRole('menu')).not.toBeInTheDocument()
    })

    it('creates a model account, selects it, and keeps the live sheet one click away', async () => {
      const user = userEvent.setup()
      renderWithClient(<AccountControl />)
      await user.click(await screen.findByRole('button', { name: /^Account:/ }))
      await user.click(await screen.findByRole('menuitem', { name: 'New account…' }))

      const dialog = await screen.findByRole('dialog', { name: 'New account' })
      expect(within(dialog).getByLabelText('Fee per contract')).toHaveValue('1.26')
      // XSP defaults to the SPX fee since 0.6.1.
      expect(within(dialog).getByLabelText('Fee per contract (XSP)')).toHaveValue('1.26')
      const create = within(dialog).getByRole('button', { name: 'Create' })
      expect(create).toBeDisabled()

      await user.type(within(dialog).getByLabelText('Account name'), 'Iron fly lab')
      await user.click(create)

      const button = await screen.findByRole('button', { name: 'Account: Iron fly lab' })
      expect(button).toHaveTextContent('model')
      expect(screen.queryByRole('dialog')).not.toBeInTheDocument()

      await user.click(button)
      const menu = await screen.findByRole('menu', { name: 'Accounts' })
      const rows = await within(menu).findAllByRole('menuitemradio')
      expect(rows).toHaveLength(2)

      // One click back to the live account.
      await user.click(within(menu).getByRole('menuitemradio', { name: /live trades/ }))
      expect(await screen.findByRole('button', { name: /^Account: docs\.google\.com/ })).toBeInTheDocument()
    })

    it('shows a server refusal in the New account dialog', async () => {
      const user = userEvent.setup()
      renderWithClient(<AccountControl />)
      await user.click(await screen.findByRole('button', { name: /^Account:/ }))
      await user.click(await screen.findByRole('menuitem', { name: 'New account…' }))
      const dialog = await screen.findByRole('dialog', { name: 'New account' })
      await user.type(within(dialog).getByLabelText('Account name'), '!!!')
      await user.click(within(dialog).getByRole('button', { name: 'Create' }))
      expect(await within(dialog).findByRole('alert')).toHaveTextContent(/letters or digits/)
    })

    it('rejects a fee with three decimals before sending', async () => {
      const user = userEvent.setup()
      renderWithClient(<AccountControl />)
      await user.click(await screen.findByRole('button', { name: /^Account:/ }))
      await user.click(await screen.findByRole('menuitem', { name: 'New account…' }))
      const dialog = await screen.findByRole('dialog', { name: 'New account' })
      await user.type(within(dialog).getByLabelText('Account name'), 'Lab')
      const fee = within(dialog).getByLabelText('Fee per contract')
      await user.clear(fee)
      await user.type(fee, '1.234')
      expect(within(dialog).getByRole('button', { name: 'Create' })).toBeDisabled()
    })

    it('edits a model account\'s fees', async () => {
      const user = userEvent.setup()
      renderWithClient(<AccountControl />)
      mockRequest('/accounts', { method: 'POST', body: JSON.stringify({ name: 'Lab' }) })
      await user.click(await screen.findByRole('button', { name: /^Account:/ }))
      await user.click(await screen.findByRole('menuitem', { name: 'Edit fees for Lab' }))

      const dialog = await screen.findByRole('dialog', { name: /Edit fees/ })
      const fee = within(dialog).getByLabelText('Fee per contract')
      await user.clear(fee)
      await user.type(fee, '0.65')
      await user.click(within(dialog).getByRole('button', { name: 'Save' }))

      await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument())
      const row = (mockRequest('/accounts') as { accounts: { id: string; fees: { fee_per_contract: number } }[] }).accounts.find(
        (a) => a.id === 'lab',
      )
      expect(row?.fees.fee_per_contract).toBe(0.65)
    })

    describe('Delete', () => {
      const createLab = (extra: object = {}) =>
        mockRequest('/accounts', { method: 'POST', body: JSON.stringify({ name: 'Lab', ...extra }) })
      const listed = () =>
        (mockRequest('/accounts') as { accounts: { id: string }[] }).accounts.map((a) => a.id)

      const openDelete = async () => {
        const user = userEvent.setup()
        renderWithClient(<AccountControl />)
        await user.click(await screen.findByRole('button', { name: /^Account:/ }))
        await user.click(await screen.findByRole('menuitem', { name: 'Delete Lab' }))
        const dialog = await screen.findByRole('dialog', { name: /Delete account/ })
        return { user, dialog }
      }

      it('is offered on model rows only, never on the live sheet or an import', async () => {
        mockRequest('/trades/source', {
          method: 'PUT',
          body: JSON.stringify({ source: { kind: 'csv', path: '/home/t/legs.csv' } }),
        })
        createLab({ select: false })
        const user = userEvent.setup()
        renderWithClient(<AccountControl />)
        await user.click(await screen.findByRole('button', { name: /^Account:/ }))
        const menu = await screen.findByRole('menu', { name: 'Accounts' })
        await within(menu).findByRole('menuitemradio', { name: /legs\.csv/ })
        const deletes = within(menu).getAllByRole('menuitem', { name: /^Delete / })
        expect(deletes.map((b) => b.getAttribute('aria-label'))).toEqual(['Delete Lab'])
      })

      it('asks first, naming the account, with Cancel focused; Cancel keeps it', async () => {
        createLab({ select: false })
        const { user, dialog } = await openDelete()
        expect(dialog).toHaveTextContent(/Delete the model account Lab\?/)
        expect(dialog).toHaveTextContent(/deleted permanently, and this cannot be undone/)
        const cancel = within(dialog).getByRole('button', { name: 'Cancel' })
        expect(cancel).toHaveFocus()
        await user.click(cancel)
        expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
        expect(listed()).toContain('lab')
        expect(screen.getByRole('button', { name: /^Account:/ })).toHaveFocus()
      })

      it('Escape keeps it too', async () => {
        createLab({ select: false })
        const { user } = await openDelete()
        await user.keyboard('{Escape}')
        expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
        expect(listed()).toContain('lab')
      })

      it('confirming deletes it and the menu no longer lists it', async () => {
        createLab({ select: false })
        const { user, dialog } = await openDelete()
        await user.click(within(dialog).getByRole('button', { name: 'Delete account' }))
        await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument())
        expect(listed()).not.toContain('lab')

        await user.click(screen.getByRole('button', { name: /^Account:/ }))
        const menu = await screen.findByRole('menu', { name: 'Accounts' })
        await within(menu).findByRole('menuitemradio', { name: /live trades/ })
        expect(within(menu).queryByRole('menuitemradio', { name: /Lab/ })).not.toBeInTheDocument()
      })

      it('says how many trades the active account holds, and falls back as Clear does', async () => {
        createLab()
        seedMockAccountTrade('lab', {
          id: 'fly-2026-08-01',
          name: 'Fly',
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
              qty: -1,
            },
          ],
        })
        const user = userEvent.setup()
        renderWithClient(<AccountControl />)
        await user.click(await screen.findByRole('button', { name: 'Account: Lab' }))
        await user.click(await screen.findByRole('menuitem', { name: 'Delete Lab' }))
        const dialog = await screen.findByRole('dialog', { name: /Delete account/ })
        expect(await within(dialog).findByText(/It holds 1 open trade and 0 closed trades/)).toBeInTheDocument()

        await user.click(within(dialog).getByRole('button', { name: 'Delete account' }))
        // The mock's Clear lands on the demo book; never on another account
        // (the live sheet stays listed but is not chosen).
        expect(await screen.findByRole('button', { name: 'Account: demo book' })).toBeInTheDocument()
        expect(listed()).not.toContain('lab')
      })

      it('shows a refusal in the dialog and keeps it open', async () => {
        createLab({ select: false })
        const { user, dialog } = await openDelete()
        // Gone behind the dialog's back: the server answers 404.
        mockRequest('/accounts/lab', { method: 'DELETE' })
        await user.click(within(dialog).getByRole('button', { name: 'Delete account' }))
        expect(await within(dialog).findByRole('alert')).toHaveTextContent(/Could not delete the account: no such account/)
        expect(within(dialog).getByRole('button', { name: 'Delete account' })).toBeEnabled()
      })
    })

    it('"Import sheet or CSV…" opens the existing import dialog', async () => {
      const user = userEvent.setup()
      renderWithClient(<AccountControl />)
      await user.click(await screen.findByRole('button', { name: /^Account:/ }))
      await user.click(await screen.findByRole('menuitem', { name: 'Import sheet or CSV…' }))
      expect(await screen.findByRole('dialog', { name: 'Import trades' })).toBeInTheDocument()
    })
  })
})
