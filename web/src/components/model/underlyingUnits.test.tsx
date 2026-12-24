/** Shares and index units (0.10.0) through the components, against the mock
 *  API on the demo book's valuation day (2026-08-31). */

import { act, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { call } from '../../api/client'
import { mockRequest, mockSnapshot, resetMockTradeSource, setMockTradeUnits } from '../../api/mock'
import { queryKeys, useSetTimeTravel } from '../../api/queries'
import type { CommitModelRequest, RiskGraphRequest, TradesResponse, UnderlyingStats } from '../../api/types'
import { MINUS } from '../../lib/model'
import { useAppStore } from '../../store/appStore'
import { renderWithClient, resetAppStore } from '../../test/utils'
import { NewAccountDialog } from '../NewAccountDialog'
import { TradeDetail } from '../TradeDetail'
import { ModelTab } from './ModelTab'

vi.mock('../graph/RiskChart', () => ({
  RiskChart: ({ ariaLabel }: { ariaLabel: string }) => <div data-testid="risk-chart" aria-label={ariaLabel} />,
}))

vi.mock('../../api/client', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../../api/client')>()
  return { ...actual, call: vi.fn(actual.call) }
})

const STRANGLE = 'oct-strangle-2026-08-24'

beforeEach(() => {
  vi.useFakeTimers({ toFake: ['Date'] })
  vi.setSystemTime(new Date('2026-08-31T16:00:00Z'))
  resetAppStore()
  resetMockTradeSource()
})

afterEach(() => {
  vi.useRealTimers()
  vi.mocked(call).mockClear()
})

const trades = (): TradesResponse['trades'] => (mockRequest('/trades') as TradesResponse).trades

function onAcme(): void {
  mockRequest('/underlyings/active', { method: 'PUT', body: JSON.stringify({ symbol: 'ACME' }) })
  useAppStore.getState().adoptGroup('ACME')
}

const row = (): HTMLElement => screen.getByRole('region', { name: 'Underlying' })
const cellOf = (col: string): HTMLElement => row().querySelector<HTMLElement>(`td[data-col="${col}"]`)!
const ticket = (): HTMLElement => screen.getByRole('region', { name: 'Model ticket' })
const ticketLines = (): HTMLElement => within(ticket()).getByRole('list', { name: 'Modeled legs' })
const setups = (): HTMLElement => screen.getByRole('region', { name: 'Trade setups' })

async function typeUnits(user: ReturnType<typeof userEvent.setup>, label: string, text: string): Promise<void> {
  const input = within(row()).getByRole('spinbutton', { name: label })
  await user.clear(input)
  await user.type(input, `${text}{Enter}`)
}

function requests<T>(command: string): T[] {
  return vi
    .mocked(call)
    .mock.calls.filter(([name]) => name === command)
    .map(([, args]) => (args as { request: T }).request)
}

describe('the underlying row', () => {
  it('has the columns, and sits before the expiry strip in the chain view', async () => {
    renderWithClient(<ModelTab trades={trades()} />)
    expect(
      within(row())
        .getAllByRole('columnheader')
        .map((th) => th.textContent),
    ).toEqual(['Symbol', 'Last', 'Change', 'Open', 'High', 'Low', 'IV 30d', 'Model', 'Position'])
    await waitFor(() => expect(cellOf('last')).not.toHaveTextContent('—'))
    await waitFor(() => expect(cellOf('iv')).toHaveTextContent('%'))
    for (const col of ['open', 'high', 'low']) expect(cellOf(col)).not.toHaveTextContent('—')
    expect(cellOf('iv')).toHaveAttribute('title', expect.stringMatching(/^30-day at-the-money implied volatility, /))
    const strip = await screen.findByRole('toolbar', { name: 'Expirations' })
    expect(row().compareDocumentPosition(strip) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy()
  })

  it('is there in the graph view too, and follows the XSP pill', async () => {
    const user = userEvent.setup({ delay: null })
    useAppStore.getState().setModelView('graph')
    renderWithClient(<ModelTab trades={trades()} />)
    expect(within(row()).getByRole('rowheader')).toHaveTextContent('SPX')
    await user.click(screen.getByRole('button', { name: 'XSP' }))
    expect(within(row()).getByRole('rowheader')).toHaveTextContent('XSP')
    expect(within(row()).getByRole('spinbutton', { name: 'Model quantity, XSP units' })).toBeInTheDocument()
  })

  it('takes a quantity past the option limit and clamps at 100,000', async () => {
    const user = userEvent.setup({ delay: null })
    onAcme()
    renderWithClient(<ModelTab trades={trades()} />)
    await typeUnits(user, 'Model quantity, ACME shares', '1500')
    expect(useAppStore.getState().model.units).toEqual([{ underlying: 'ACME', qty: 1500 }])
    const input = within(row()).getByRole('spinbutton', { name: 'Model quantity, ACME shares' })
    expect(input).toHaveAttribute('aria-valuemax', '100000')
    expect(input).toHaveAttribute('aria-valuemin', '-100000')
    await user.type(input, '{ArrowUp}{Enter}')
    expect(useAppStore.getState().model.units[0]?.qty).toBe(1501)
    await typeUnits(user, 'Model quantity, ACME shares', '-200000')
    expect(useAppStore.getState().model.units[0]?.qty).toBe(-100000)
  })

  it('never shows the range or IV of another instant beside a past price', async () => {
    const statsOf = (as_of: string, iv: number): UnderlyingStats => ({
      ...(mockRequest('/underlying/stats?underlying=SPX') as UnderlyingStats),
      as_of,
      iv,
      ...(iv === 0.9 ? {} : { open: null, high: null, low: null, session: null }),
    })
    const original = vi.mocked(call).getMockImplementation()!
    let answer: () => Promise<UnderlyingStats> = () => Promise.resolve(statsOf('2026-08-31T16:00:00Z', 0.9))
    vi.mocked(call).mockImplementation(((command: string, args?: never) =>
      command === 'underlying_stats' ? answer() : original(command as never, args)) as typeof call)
    try {
      const { client } = renderWithClient(<ModelTab trades={trades()} />)
      await waitFor(() => expect(cellOf('iv')).toHaveTextContent('90.0%'))
      expect(cellOf('high')).not.toHaveTextContent('—')
      const blank = (): void => {
        for (const col of ['open', 'high', 'low', 'iv']) expect(cellOf(col)).toHaveTextContent('—')
      }
      const travelTo = (as_of: string): void => {
        act(() => {
          client.setQueryData(queryKeys.snapshot('SPX'), { ...mockSnapshot(), historical: true, as_of })
        })
      }

      // The past answer is still on its way: dashes, not today's figures.
      let deliver: (stats: UnderlyingStats) => void = () => undefined
      answer = () => new Promise((resolve) => (deliver = resolve))
      travelTo('2026-08-25T14:00:00Z')
      await waitFor(blank)
      act(() => deliver(statsOf('2026-08-25T14:00:00Z', 0.2)))
      await waitFor(() => expect(cellOf('iv')).toHaveTextContent('20.0%'))

      // Another past instant, and a server that answers for the one before.
      answer = () => Promise.resolve(statsOf('2026-08-25T14:00:00Z', 0.2))
      travelTo('2026-08-26T14:00:00Z')
      await waitFor(blank)
      await waitFor(() => expect(client.isFetching({ queryKey: ['underlying-stats'] })).toBe(0))
      blank()
    } finally {
      vi.mocked(call).mockImplementation(original)
    }
  })

  it('drops every kept range and IV when the clock is set', async () => {
    const original = vi.mocked(call).getMockImplementation()!
    vi.mocked(call).mockImplementation(((command: string, args?: never) =>
      command === 'set_time_travel'
        ? Promise.resolve(mockRequest('/time'))
        : original(command as never, args)) as typeof call)
    function Travel() {
      const set = useSetTimeTravel()
      return (
        <button type="button" onClick={() => set.mutate({ at: '2026-08-25T14:00:00Z' } as never)}>
          travel
        </button>
      )
    }
    try {
      const user = userEvent.setup({ delay: null })
      const { client } = renderWithClient(<Travel />)
      const key = queryKeys.underlyingStats('SPX', null, 'SPX')
      client.setQueryDefaults(key, { gcTime: Infinity })
      client.setQueryData(key, { iv: 0.2 })
      await user.click(screen.getByRole('button', { name: 'travel' }))
      await waitFor(() => expect(client.getQueryData(key)).toBeUndefined())
    } finally {
      vi.mocked(call).mockImplementation(original)
    }
  })

  it('counts what the drawn trades hold in Position', async () => {
    setMockTradeUnits(STRANGLE, [{ underlying: 'SPX', qty: -3 }])
    renderWithClient(<ModelTab trades={trades()} />)
    expect(cellOf('pos')).toHaveTextContent(`${MINUS}3`)
    expect(cellOf('pos').className).toContain('text-neg')
    act(() => useAppStore.getState().setSelected(['nov-condor-2026-08-26']))
    expect(cellOf('pos')).toHaveTextContent('')
  })
})

describe('modeled shares in the ticket', () => {
  it('lists, counts, orders and removes them', async () => {
    const user = userEvent.setup({ delay: null })
    onAcme()
    renderWithClient(<ModelTab trades={trades()} />)
    expect(within(ticket()).getByText(/No modeled legs/)).toBeInTheDocument()
    await typeUnits(user, 'Model quantity, ACME shares', '100')
    expect(ticketLines()).toHaveTextContent('+100×ACME shares@ 187.50')
    expect(within(ticket()).getByText('1 leg')).toBeInTheDocument()
    const orders = await within(ticket()).findByRole('group', { name: 'Orders' })
    await waitFor(() => expect(orders).toHaveTextContent('BUY +100 ACME @187.50 LMT'))
    expect(within(orders).getByText('Stock')).toBeInTheDocument()
    expect(within(orders).getByRole('button', { name: 'Copy all orders' })).toBeEnabled()
    expect(within(orders).getByText('1 order')).toBeInTheDocument()
    await waitFor(() =>
      expect(requests<{ model_units?: unknown }>('portfolio').at(-1)?.model_units).toEqual([
        { underlying: 'ACME', qty: 100 },
      ]),
    )
    await user.click(within(ticket()).getByRole('button', { name: 'Remove ACME shares from the model' }))
    expect(useAppStore.getState().model.units).toEqual([])
  })

  it('says why index units have no order line', async () => {
    const user = userEvent.setup({ delay: null })
    renderWithClient(<ModelTab trades={trades()} />)
    await typeUnits(user, 'Model quantity, SPX units', '5')
    const orders = await within(ticket()).findByRole('group', { name: 'Orders' })
    await waitFor(() => expect(orders).toHaveTextContent('SPX units are not tradable'))
    expect(orders).not.toHaveTextContent('net to nothing')
    expect(within(orders).getByRole('button', { name: 'Copy all orders' })).toBeDisabled()
    expect(screen.getByRole('button', { name: 'Clear modeled trades' })).toBeEnabled()
  })

  it('draws them, and compares against the position without them', async () => {
    const user = userEvent.setup({ delay: null })
    useAppStore.setState({ selected: [STRANGLE] })
    useAppStore.getState().setModelView('graph')
    renderWithClient(<ModelTab trades={trades()} />)
    await typeUnits(user, 'Model quantity, SPX units', '5')
    await waitFor(() => expect(screen.getByTestId('risk-chart')).toBeInTheDocument())
    expect(screen.getByText('Model · 1 leg')).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: /compare position/i }))
    await waitFor(() => {
      const sent = requests<RiskGraphRequest>('risk_graph')
      expect(sent.some((r) => r.model_units?.length === 1)).toBe(true)
      expect(
        sent.some((r) => r.trade_ids.length === 1 && r.model_legs.length === 0 && !('model_units' in r)),
      ).toBe(true)
    })
  })

  it('closes held shares with Close', async () => {
    const user = userEvent.setup({ delay: null })
    setMockTradeUnits(STRANGLE, [{ underlying: 'SPX', qty: 7 }])
    useAppStore.setState({ selected: [STRANGLE] })
    renderWithClient(<ModelTab trades={trades()} />)
    const close = within(setups()).getByRole('button', { name: 'Close' })
    await waitFor(() => expect(close).toBeEnabled())
    await user.click(close)
    expect(useAppStore.getState().model.units).toEqual([{ underlying: 'SPX', qty: -7 }])
    expect(useAppStore.getState().model.legs).toHaveLength(2)
    expect(within(setups()).getByRole('status')).toHaveTextContent(`Units: ${MINUS}7 SPX`)
  })
})

describe('committing units', () => {
  it('prices a unit row, previews it and pins the previewed price', async () => {
    const user = userEvent.setup({ delay: null })
    mockRequest('/accounts', { method: 'POST', body: JSON.stringify({ name: 'Lab' }) })
    onAcme()
    renderWithClient(<ModelTab trades={trades()} />)
    await typeUnits(user, 'Model quantity, ACME shares', '100')
    const commit = within(ticket()).getByRole('button', { name: 'Commit' })
    await waitFor(() => expect(commit).toHaveAttribute('aria-disabled', 'false'))
    await user.click(commit)
    const dialog = screen.getByRole('dialog', { name: 'Commit to Lab' })
    await waitFor(() =>
      expect(within(dialog).getByRole('textbox', { name: 'Price for ACME shares' })).toHaveValue('187.50'),
    )
    await user.click(within(dialog).getByRole('radio', { name: 'New trade' }))
    await user.type(within(dialog).getByRole('textbox', { name: 'New trade name' }), 'Shares')
    await waitFor(() => expect(within(dialog).getByLabelText('Commit preview')).toHaveTextContent('1 added'))
    const submit = within(dialog).getByRole('button', { name: 'Commit' })
    await waitFor(() => expect(submit).toBeEnabled())
    await user.click(submit)
    await screen.findByRole('dialog', { name: 'Committed' })
    const real = requests<CommitModelRequest>('commit_model').filter((r) => !r.dry_run)
    expect(real).toHaveLength(1)
    expect(real[0]?.legs).toEqual([])
    expect(real[0]?.units).toEqual([{ underlying: 'ACME', qty: 100, price: 187.5 }])
    expect(useAppStore.getState().model.units).toEqual([])
  })
})

describe('TradeDetail', () => {
  it('lists held units as rows', () => {
    setMockTradeUnits(STRANGLE, [{ underlying: 'SPX', qty: 4, avg_cost: 7700 }])
    const trade = trades().find((t) => t.id === STRANGLE)!
    renderWithClient(<TradeDetail trade={trade} />)
    const line = screen.getByText('SPX units').closest('tr')!
    expect(line).toHaveTextContent('7700.00')
    expect(within(line).getAllByRole('cell')[2]).toHaveTextContent('—')
  })
})

describe('the per-share fee', () => {
  it('is a field of New account, validated and sent', async () => {
    const user = userEvent.setup({ delay: null })
    renderWithClient(<NewAccountDialog onClose={() => {}} />)
    const fee = screen.getByRole('textbox', { name: 'Fee per share' })
    expect(fee).toHaveValue('0.00')
    await user.type(screen.getByRole('textbox', { name: 'Account name' }), 'Fees')
    await user.clear(fee)
    await user.type(fee, '2')
    expect(screen.getByRole('button', { name: 'Create' })).toBeDisabled()
    await user.clear(fee)
    await user.type(fee, '0.005')
    await user.click(screen.getByRole('button', { name: 'Create' }))
    await waitFor(() =>
      expect(requests<{ fee_per_share?: number }>('create_account')[0]?.fee_per_share).toBe(0.005),
    )
  })
})
