import { screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { call } from '../../api/client'
import { mockRequest, resetMockTradeSource, seedMockAccountTrade } from '../../api/mock'
import type { CommitModelRequest, OptionContract, TradesResponse } from '../../api/types'
import { toModelContract } from '../../lib/model'
import { useAppStore, type ModelLeg } from '../../store/appStore'
import { renderWithClient, resetAppStore } from '../../test/utils'
import { CommitDialog } from './CommitDialog'
import { ModelTicket } from './ModelTicket'

vi.mock('../../api/client', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../../api/client')>()
  return { ...actual, call: vi.fn(actual.call) }
})

beforeEach(() => {
  vi.useFakeTimers({ toFake: ['Date'] })
  vi.setSystemTime(new Date('2026-08-31T16:00:00Z'))
  resetAppStore()
  resetMockTradeSource()
})
afterEach(() => {
  vi.useRealTimers()
  if (realCall !== null) vi.mocked(call).mockImplementation(realCall)
  realCall = null
  vi.mocked(call).mockClear()
})

/** Every `commit_model` request the SPA made that was a real commit. */
function realCommits(): CommitModelRequest[] {
  return vi
    .mocked(call)
    .mock.calls.filter(([command, args]) => command === 'commit_model' && !(args as { request: CommitModelRequest }).request.dry_run)
    .map(([, args]) => (args as { request: CommitModelRequest }).request)
}

function contract(strike: number): OptionContract {
  return {
    underlying: 'SPX',
    root: 'SPX',
    expiry: '2026-10-16',
    settlement: 'am',
    strike,
    right: 'put',
    multiplier: 100,
    osi: `SPX   261016P0${strike}000`,
    tos_code: `SPX261016P${strike}`,
  }
}

const LEGS: ModelLeg[] = [{ contract: contract(7500), qty: -1 }]
const MARKS = new Map<string, number | null>([['SPX261016P7500', 42.5]])

/**
 * The mock's Positions list is the fixture book whatever account is active,
 * so the open trades of the model account are served here instead: the
 * fixture's own rows, renamed.
 */
let realCall: typeof call | null = null
function serveTrades(trades: { id: string; name: string }[]): void {
  const actual = (realCall ??= vi.mocked(call).getMockImplementation() as typeof call)
  const served = (async (command: string, ...rest: unknown[]) => {
    const answer = await (actual as (...a: unknown[]) => Promise<unknown>)(command, ...rest)
    if (command !== 'trades') return answer
    const base = answer as TradesResponse
    return { ...base, trades: trades.map((t, i) => ({ ...base.trades[i % base.trades.length], ...t })) }
  }) as typeof call
  vi.mocked(call).mockImplementation(served)
}

const newAccount = () =>
  mockRequest('/accounts', { method: 'POST', body: JSON.stringify({ name: 'Lab' }) })

const open = async (legs: ModelLeg[] = LEGS, selectedIds: string[] = []) => {
  const user = userEvent.setup({ delay: null })
  useAppStore.getState().setModelLegs(legs)
  renderWithClient(<ModelTicket legs={legs} marks={MARKS} include selectedIds={selectedIds} />)
  return user
}

const commitButton = () => screen.getByRole('button', { name: 'Commit' })

describe('Commit button', () => {
  it('is disabled with the explanation on the live / non-model account', async () => {
    await open()
    await waitFor(() => expect(commitButton()).toHaveAttribute('aria-disabled', 'true'))
    expect(commitButton()).toHaveAttribute('title', expect.stringMatching(/Commit is for model accounts/))
  })

  it('is disabled on a model account with no modeled legs', async () => {
    newAccount()
    await open([])
    await waitFor(() => expect(commitButton()).toHaveAttribute('title', 'Model a leg first'))
    expect(commitButton()).toHaveAttribute('aria-disabled', 'true')
  })

  it('is enabled on a model account with a modeled leg', async () => {
    newAccount()
    await open()
    await waitFor(() => expect(commitButton()).toHaveAttribute('aria-disabled', 'false'))
  })

  it('does not open the dialog while disabled', async () => {
    const user = await open()
    await user.click(commitButton())
    expect(screen.queryByRole('dialog')).toBeNull()
  })
})

describe('Commit dialog', () => {
  const openDialog = async (legs: ModelLeg[] = LEGS, selectedIds: string[] = []) => {
    newAccount()
    const user = await open(legs, selectedIds)
    await waitFor(() => expect(commitButton()).toHaveAttribute('aria-disabled', 'false'))
    await user.click(commitButton())
    return user
  }

  it('prefills the price with the mark and asks for a trade name before previewing', async () => {
    await openDialog()
    expect(await screen.findByLabelText(/Price for SPX/)).toHaveValue('42.50')
    expect(screen.getByText(/Name the new trade/)).toBeInTheDocument()
    expect(within(screen.getByRole('dialog')).getByRole('button', { name: 'Commit' })).toBeDisabled()
  })

  it('previews a new-trade commit with a dry run, then commits and clears the model', async () => {
    const user = await openDialog()
    await user.type(await screen.findByLabelText('New trade name'), 'Put lab')
    expect(await screen.findByText(/1 added in new trade Put lab/, undefined, { timeout: 4000 })).toBeInTheDocument()
    const dialog = screen.getByRole('dialog')
    const submit = within(dialog).getByRole('button', { name: 'Commit' })
    await waitFor(() => expect(submit).toBeEnabled(), { timeout: 4000 })
    await user.click(submit)
    expect(await screen.findByText(/Committed to Lab/)).toBeInTheDocument()
    expect(useAppStore.getState().model.legs).toHaveLength(0)
  })

  it('shows the mark the server will book an untouched price at once the preview answers', async () => {
    const user = await openDialog()
    await user.type(await screen.findByLabelText('New trade name'), 'Booked')
    await screen.findByText(/1 added in new trade Booked/, undefined, { timeout: 4000 })
    const plan = mockRequest('/model/commit', {
      method: 'POST',
      body: JSON.stringify({
        legs: [{ contract: { ...contract(7500) }, qty: -1 }],
        trade_ids: [],
        new_trade_name: 'Booked',
        dry_run: true,
      }),
    }) as { legs: { price: number; price_source: string }[] }
    expect(plan.legs[0].price_source).toBe('mark')
    expect(screen.getByLabelText(/Price for SPX/)).toHaveValue(plan.legs[0].price.toFixed(2))
  })

  it('sends an edited price as given', async () => {
    const user = await openDialog()
    const price = await screen.findByLabelText(/Price for SPX/)
    await user.clear(price)
    await user.type(price, '40')
    await user.type(screen.getByLabelText('New trade name'), 'Edited')
    expect(await screen.findByText(/Net \$/, undefined, { timeout: 4000 })).toHaveTextContent(/credit/)
  })

  it('refuses a malformed price without asking the server', async () => {
    const user = await openDialog()
    const price = await screen.findByLabelText(/Price for SPX/)
    await user.clear(price)
    await user.type(price, 'abc')
    expect(screen.getByRole('alert')).toHaveTextContent(/non-negative numbers/)
  })

  it('opens on the trade ticked on Positions and shows the server verbatim when it refuses', async () => {
    await openDialog(LEGS, ['no-such-trade'])
    expect(await screen.findByRole('radio', { name: /Existing trade/ })).toBeChecked()
    expect(screen.getByRole('combobox', { name: 'Existing trade' })).toHaveValue('no-such-trade')
    // Unknown trade id: the mock answers 404 not-found and the text shows.
    expect(await screen.findByRole('alert', undefined)).toBeInTheDocument()
  })

  it('adds to any open trade of the account, picked from the list, with nothing ticked', async () => {
    newAccount()
    const seed = (name: string, strike: number) =>
      mockRequest('/model/commit', {
        method: 'POST',
        body: JSON.stringify({
          legs: [{ contract: contract(strike), qty: 1, price: 10 }],
          trade_ids: [],
          new_trade_name: name,
          dry_run: false,
        }),
      })
    const alpha = seed('Alpha', 7400) as { trade: { id: string } }
    const beta = seed('Beta', 7300) as { trade: { id: string } }
    serveTrades([
      { id: alpha.trade.id, name: 'Alpha' },
      { id: beta.trade.id, name: 'Beta' },
    ])

    const user = await open()
    await waitFor(() => expect(commitButton()).toHaveAttribute('aria-disabled', 'false'))
    await user.click(commitButton())
    // Nothing ticked: the dialog opens on New trade, and the list is one click away.
    expect(await screen.findByRole('radio', { name: 'New trade' })).toBeChecked()
    const existing = screen.getByRole('radio', { name: /Existing trade/ })
    await waitFor(() => expect(existing).toBeEnabled())
    await user.click(existing)
    const picker = screen.getByRole('combobox', { name: 'Existing trade' })
    expect(within(picker).getAllByRole('option').map((o) => o.textContent)).toEqual(
      expect.arrayContaining(['Alpha', 'Beta']),
    )
    await user.selectOptions(picker, beta.trade.id)
    await screen.findByText(/1 added in Beta/, undefined, { timeout: 4000 })
    const submit = within(screen.getByRole('dialog')).getByRole('button', { name: 'Commit' })
    await waitFor(() => expect(submit).toBeEnabled(), { timeout: 4000 })
    await user.click(submit)
    expect(await screen.findByText(/Committed to Lab/)).toBeInTheDocument()
    expect(realCommits().at(-1)).toMatchObject({ trade_ids: [beta.trade.id], new_trade_name: null })
  })

  it('offers several ticked trades together, and any one trade instead', async () => {
    await openDialog(LEGS, ['a-2026-08-01', 'b-2026-08-02'])
    const picker = await screen.findByRole('combobox', { name: 'Existing trade' })
    expect(within(picker).getByRole('option', { name: 'The 2 selected trades' })).toBeInTheDocument()
    expect(picker).toHaveValue('*selected*')
  })

  it('commits exactly the fill the preview showed for a leg left at the mark', async () => {
    const user = await openDialog()
    await user.type(await screen.findByLabelText('New trade name'), 'Pinned')
    await screen.findByText(/1 added in new trade Pinned/, undefined, { timeout: 4000 })
    const previewed = (
      mockRequest('/model/commit', {
        method: 'POST',
        body: JSON.stringify({ legs: [{ contract: contract(7500), qty: -1 }], trade_ids: [], new_trade_name: 'Pinned', dry_run: true }),
      }) as { legs: { price: number }[] }
    ).legs[0].price
    const submit = within(screen.getByRole('dialog')).getByRole('button', { name: 'Commit' })
    await waitFor(() => expect(submit).toBeEnabled(), { timeout: 4000 })
    await user.click(submit)
    await screen.findByText(/Committed to Lab/)
    // Sent with the price, so a mark that moved after the preview cannot
    // change what is written.
    expect(realCommits()).toHaveLength(1)
    expect(realCommits()[0].legs[0].price).toBe(previewed)
  })

  it('cannot be dismissed while the commit is in flight, and clears the model even if unmounted', async () => {
    const actual = await vi.importActual<typeof import('../../api/client')>('../../api/client')
    let release: () => void = () => undefined
    vi.mocked(call).mockImplementation((command, args, signal) => {
      if (command === 'commit_model' && !(args as { request: CommitModelRequest }).request.dry_run) {
        return new Promise((resolve, reject) => {
          release = () => void actual.call(command, args, signal).then(resolve, reject)
        })
      }
      return actual.call(command, args, signal)
    })
    try {
      newAccount()
      const user = userEvent.setup({ delay: null })
      useAppStore.getState().setModelLegs(LEGS)
      const view = renderWithClient(<ModelTicket legs={LEGS} marks={MARKS} include selectedIds={[]} />)
      await waitFor(() => expect(commitButton()).toHaveAttribute('aria-disabled', 'false'))
      await user.click(commitButton())
      await user.type(await screen.findByLabelText('New trade name'), 'Flight')
      const submit = within(screen.getByRole('dialog')).getByRole('button', { name: 'Commit' })
      await waitFor(() => expect(submit).toBeEnabled(), { timeout: 4000 })
      await user.click(submit)
      await screen.findByRole('button', { name: 'Committing…' })

      await user.keyboard('{Escape}')
      expect(screen.getByRole('heading', { name: /Commit to Lab/ })).toBeInTheDocument()

      // Gone anyway (the tab switched): the write still clears the model.
      view.unmount()
      release()
      await waitFor(() => expect(useAppStore.getState().model.legs).toHaveLength(0))
    } finally {
      vi.mocked(call).mockImplementation(actual.call)
    }
  })

  it('keeps a settled preview when the parent re-renders with the same selection', async () => {
    newAccount()
    useAppStore.getState().setModelLegs(LEGS)
    const user = userEvent.setup({ delay: null })
    const dialog = (ids: string[]) => (
      <CommitDialog legs={LEGS} marks={MARKS} selectedIds={ids} accountName="Lab" onClose={() => undefined} />
    )
    const view = renderWithClient(dialog([]))
    await user.type(await screen.findByLabelText('New trade name'), 'Steady')
    const submit = () => within(screen.getByRole('dialog')).getByRole('button', { name: 'Commit' })
    await waitFor(() => expect(submit()).toBeEnabled(), { timeout: 4000 })
    // A fresh array with the same (no) ids, as ModelTab passes on every render.
    view.rerender(dialog([]))
    expect(submit()).toBeEnabled()
    expect(screen.queryByText('Previewing…')).toBeNull()
  })

  it('disables the existing-trade target on an account with no open trades', async () => {
    serveTrades([])
    await openDialog()
    expect(await screen.findByRole('radio', { name: /Existing trade/ })).toBeDisabled()
  })
})

describe('Commit dialog: an expired leg', () => {
  // Valuation day 2026-08-31, mock spot 7750: an August 7800 put settled 50
  // in the money.
  const lapsed: OptionContract = {
    ...contract(7800),
    root: 'SPXW',
    settlement: 'pm',
    expiry: '2026-08-21',
    osi: 'SPXW  260821P07800000',
    tos_code: 'SPXW260821P7800',
  }
  const AUG_TRADE = 'aug-2026-08-01'
  const seeded = () => {
    newAccount()
    seedMockAccountTrade('lab', {
      id: AUG_TRADE,
      name: 'Aug',
      legs: [{ contract: toModelContract(lapsed), qty: -1 }],
    })
  }

  it('prefills the settlement value, says so, and commits that very price with no fee', async () => {
    seeded()
    const legs: ModelLeg[] = [{ contract: lapsed, qty: 1, expiredClose: true }]
    const user = await open(legs, [AUG_TRADE])
    await waitFor(() => expect(commitButton()).toHaveAttribute('aria-disabled', 'false'))
    await user.click(commitButton())
    const dialog = await screen.findByRole('dialog')
    expect(dialog).toHaveTextContent(/booked at its settlement value, dated its expiry, with no fee/)
    const field = within(dialog).getByLabelText('Price for SPXW 21 AUG 26 7800 P (settlement value)')
    expect(field).toHaveAttribute('placeholder', 'settlement')
    // No chain quotes it: empty until the dry run states the settlement.
    await waitFor(() => expect(field).toHaveValue('50.00'), { timeout: 4000 })
    expect(within(dialog).getByText('expired · settlement')).toBeInTheDocument()
    expect(await within(dialog).findByText(/1 row closed \(0 split\), 0 added/)).toBeInTheDocument()
    expect(within(dialog).getByText(/Fees \$0\.00/)).toBeInTheDocument()

    const submit = within(dialog).getByRole('button', { name: 'Commit' })
    await waitFor(() => expect(submit).toBeEnabled(), { timeout: 4000 })
    await user.click(submit)
    expect(await screen.findByText(/Committed to Lab: 0 rows added, 1 closed/)).toBeInTheDocument()
    expect(realCommits()).toHaveLength(1)
    expect(realCommits()[0]).toMatchObject({ trade_ids: [AUG_TRADE], new_trade_name: null })
    expect(realCommits()[0].legs).toEqual([
      {
        contract: { underlying: 'SPX', root: 'SPXW', expiry: '2026-08-21', settlement: 'pm', strike: 7800, right: 'put', multiplier: 100 },
        qty: 1,
        price: 50,
      },
    ])
    expect(useAppStore.getState().model.legs).toHaveLength(0)
  })

  it('takes a typed price instead of the settlement', async () => {
    seeded()
    const legs: ModelLeg[] = [{ contract: lapsed, qty: 1, expiredClose: true }]
    const user = await open(legs, [AUG_TRADE])
    await waitFor(() => expect(commitButton()).toHaveAttribute('aria-disabled', 'false'))
    await user.click(commitButton())
    const field = await screen.findByLabelText(/Price for SPXW 21 AUG 26 7800 P/)
    await waitFor(() => expect(field).toHaveValue('50.00'), { timeout: 4000 })
    await user.clear(field)
    await user.type(field, '49.5')
    const submit = within(screen.getByRole('dialog')).getByRole('button', { name: 'Commit' })
    await waitFor(() => expect(submit).toBeEnabled(), { timeout: 4000 })
    await user.click(submit)
    await screen.findByText(/Committed to Lab/)
    expect(realCommits()[0].legs[0].price).toBe(49.5)
  })

  it('shows the server\'s refusal when the expired quantity would open', async () => {
    seeded()
    const legs: ModelLeg[] = [{ contract: lapsed, qty: 2, expiredClose: true }]
    const user = await open(legs, [AUG_TRADE])
    await waitFor(() => expect(commitButton()).toHaveAttribute('aria-disabled', 'false'))
    await user.click(commitButton())
    const dialog = await screen.findByRole('dialog')
    expect(await within(dialog).findByRole('alert', {}, { timeout: 4000 })).toHaveTextContent(
      /SPXW260821P7800 expired on 2026-08-21: an expired contract can only close/,
    )
    expect(within(dialog).getByRole('button', { name: 'Commit' })).toBeDisabled()
  })
})
