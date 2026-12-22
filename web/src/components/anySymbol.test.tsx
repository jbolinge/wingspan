/** The components of the active underlying: the symbol box, the Positions
 *  selector, the status bar, the American-style note and the Model toolbar. */

import { act, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it } from 'vitest'
import {
  mockRequest,
  setMockDelayedStock,
} from '../api/mock'
import { useGroupHandover, useSetUnderlying } from '../api/queries'
import type { TradesResponse } from '../api/types'
import { priceDp, priceSteps } from '../lib/steps'
import { useAppStore } from '../store/appStore'
import { renderWithClient, resetAppStore } from '../test/utils'
import { GroupNote } from './GroupNote'
import { GroupSelect, TradesElsewhere } from './GroupSelect'
import { ModelTab } from './model/ModelTab'
import { StatusBar } from './StatusBar'
import { SymbolBox } from './SymbolBox'

beforeEach(() => {
  resetAppStore()
  setMockDelayedStock(false)
})

/** The server and the store both on ACME, as after a switch. */
function onAcme(): void {
  mockRequest('/underlyings/active', { method: 'PUT', body: JSON.stringify({ symbol: 'ACME' }) })
  useAppStore.getState().adoptGroup('ACME')
}

function Box() {
  useGroupHandover()
  return <SymbolBox set={useSetUnderlying()} />
}

const box = (): HTMLElement => screen.getByRole('combobox', { name: 'Symbol' })

describe('SymbolBox', () => {
  it('is empty in group SPX and lists the book’s symbols with their open counts', async () => {
    const user = userEvent.setup()
    renderWithClient(<Box />)
    expect(box()).toHaveValue('')
    expect(box()).toHaveAttribute('placeholder', 'Symbol…')
    expect(box()).toHaveAttribute('aria-expanded', 'false')
    await user.click(box())
    const list = await screen.findByRole('listbox', { name: 'Symbols' })
    const names = within(list).getAllByRole('option').map((o) => o.textContent)
    expect(names).toEqual(['SPX5 open', 'ACME1 open'])
    expect(box()).toHaveAttribute('aria-expanded', 'true')
  })

  it('moves with the arrow keys, takes the highlighted symbol on Enter and closes on Escape', async () => {
    const user = userEvent.setup()
    renderWithClient(<Box />)
    await user.click(box())
    await screen.findByRole('option', { name: /ACME/ })
    await user.keyboard('{ArrowDown}{ArrowDown}')
    const acme = screen.getByRole('option', { name: /ACME/ })
    expect(acme).toHaveAttribute('aria-selected', 'true')
    expect(box()).toHaveAttribute('aria-activedescendant', acme.id)
    await user.keyboard('{ArrowUp}')
    expect(screen.getByRole('option', { name: /SPX/ })).toHaveAttribute('aria-selected', 'true')
    await user.keyboard('{Escape}')
    expect(screen.queryByRole('option')).not.toBeInTheDocument()
    expect(box()).toHaveAttribute('aria-expanded', 'false')
    await user.keyboard('{ArrowDown}{ArrowDown}{Enter}')
    await waitFor(() => expect(useAppStore.getState().group).toBe('ACME'))
    await waitFor(() => expect(box()).toHaveValue('ACME'))
  })

  it('uppercases what is typed and submits it on Enter', async () => {
    const user = userEvent.setup()
    renderWithClient(<Box />)
    await user.type(box(), 'acme')
    expect(box()).toHaveValue('ACME')
    await user.keyboard('{Enter}')
    await waitFor(() => expect(useAppStore.getState().group).toBe('ACME'))
  })

  it('shows the server’s refusal as an alert and keeps the previous symbol active', async () => {
    const user = userEvent.setup()
    renderWithClient(<Box />)
    await user.type(box(), 'zzzz{Enter}')
    expect(await screen.findByRole('alert')).toHaveTextContent('No price for ZZZZ')
    expect(useAppStore.getState().group).toBe('SPX')
    expect(box()).toHaveValue('ZZZZ')
    // Typing again withdraws the refusal.
    await user.type(box(), '{Backspace}')
    expect(screen.queryByRole('alert')).not.toBeInTheDocument()
    await user.clear(box())
    await user.type(box(), 'vix{Enter}')
    expect(await screen.findByRole('alert')).toHaveTextContent('VIX options are not supported')
    await user.tab()
    expect(box()).toHaveValue('')
  })

  it('selects its text after a switch and after Escape, so the next symbol replaces it', async () => {
    const user = userEvent.setup()
    renderWithClient(<Box />)
    await user.type(box(), 'acme{Enter}')
    await waitFor(() => expect(useAppStore.getState().group).toBe('ACME'))
    await waitFor(() => expect(box()).not.toHaveAttribute('readonly'))
    expect(box()).toHaveFocus()
    await user.keyboard('zz')
    expect(box()).toHaveValue('ZZ')
    // Once closes the list (if open), once more drops the draft.
    await user.keyboard('{Escape}{Escape}')
    expect(box()).toHaveValue('ACME')
    await user.keyboard('spx{Enter}')
    await waitFor(() => expect(useAppStore.getState().group).toBe('SPX'))
    await waitFor(() => expect(box()).toHaveValue(''))
  })

  it.each(['xsp', '$XSP'])('opens the XSP chain on %s, from SPX and from a stock', async (typed) => {
    const user = userEvent.setup()
    renderWithClient(<Box />)
    await user.type(box(), `${typed}{Enter}`)
    await waitFor(() => expect(useAppStore.getState().model.underlying).toBe('XSP'))
    await waitFor(() => expect(box()).toHaveValue(''))
    await user.keyboard('spxw{Enter}')
    await waitFor(() => expect(useAppStore.getState().model.underlying).toBe('SPX'))
    await waitFor(() => expect(box()).toHaveValue(''))
    await user.keyboard('acme{Enter}')
    await waitFor(() => expect(useAppStore.getState().group).toBe('ACME'))
    await waitFor(() => expect(box()).not.toHaveAttribute('readonly'))
    await user.keyboard(`${typed}{Enter}`)
    await waitFor(() => expect(useAppStore.getState().group).toBe('SPX'))
    await waitFor(() => expect(useAppStore.getState().model.underlying).toBe('XSP'))
  })

  it('offers a symbol that only has parked model legs', async () => {
    const user = userEvent.setup()
    useAppStore.getState().adoptGroup('MSFT')
    useAppStore.getState().setModelQty(
      {
        underlying: 'MSFT', root: 'MSFT', expiry: '2099-01-15', settlement: 'pm', strike: 400, right: 'call',
        multiplier: 100, osi: 'MSFT  990115C00400000', tos_code: 'MSFT990115C400',
      },
      1,
    )
    useAppStore.getState().adoptGroup('SPX')
    renderWithClient(<SymbolBoxOnly />)
    await user.click(box())
    expect(await screen.findByRole('option', { name: /MSFT.*model/ })).toBeInTheDocument()
  })
})

function SymbolBoxOnly() {
  return <SymbolBox set={useSetUnderlying()} />
}

function Selector() {
  useGroupHandover()
  return (
    <>
      <GroupSelect />
      <TradesElsewhere kind="open" />
    </>
  )
}

describe('GroupSelect', () => {
  it('is a labelled select of the groups with their counts, and switches', async () => {
    const user = userEvent.setup()
    renderWithClient(<Selector />)
    const select = screen.getByRole('combobox', { name: 'Underlying' })
    await within(select).findByRole('option', { name: 'ACME (1)' })
    expect(within(select).getByRole('option', { name: 'SPX (5)' })).toBeInTheDocument()
    await user.selectOptions(select, 'ACME')
    await waitFor(() => expect(useAppStore.getState().group).toBe('ACME'))
  })

  it('says where the trades are and goes there', async () => {
    const user = userEvent.setup()
    renderWithClient(<Selector />)
    expect(await screen.findByText('No open SPX trades. 1 open on ACME.')).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: 'Show ACME' }))
    expect(await screen.findByText('No open ACME trades. 5 open on SPX.')).toBeInTheDocument()
  })
})

describe('StatusBar on another symbol', () => {
  it('names the group, and shows XSP beside its chain only', async () => {
    const snapshot = mockRequest('/market/snapshot') as { product_spots: { symbol: string; last: number }[] }
    const xsp = snapshot.product_spots.find((q) => q.symbol === 'XSP')!
    useAppStore.getState().setTab('model')
    useAppStore.getState().setModelUnderlying('XSP')
    renderWithClient(<StatusBar streamStatus="mock" />)
    expect(await screen.findByText('XSP')).toBeInTheDocument()
    expect(screen.getByText(xsp.last.toFixed(2))).toBeInTheDocument()
    act(() => useAppStore.getState().setModelView('graph'))
    expect(screen.getByText('SPX')).toBeInTheDocument()
    expect(screen.getByText('7,750.00')).toBeInTheDocument()
  })

  it('warns that a stock price is delayed', async () => {
    setMockDelayedStock(true)
    onAcme()
    renderWithClient(<StatusBar streamStatus="mock" />)
    expect(await screen.findByText('ACME')).toBeInTheDocument()
    expect(await screen.findByText('delayed')).toHaveAttribute('title', expect.stringContaining('15 minutes delayed'))
    expect(screen.getByText('187.50')).toBeInTheDocument()
  })
})

describe('GroupNote', () => {
  it('is absent for an index, shown for a stock, and stays dismissed for that symbol', async () => {
    const user = userEvent.setup()
    const spx = renderWithClient(<GroupNote />)
    expect(screen.queryByRole('note')).not.toBeInTheDocument()
    spx.unmount()

    onAcme()
    renderWithClient(<GroupNote />)
    expect(await screen.findByRole('note')).toHaveTextContent('ACME options are American-style')
    await user.click(screen.getByRole('button', { name: 'Dismiss the ACME note' }))
    expect(screen.queryByRole('note')).not.toBeInTheDocument()
    expect(useAppStore.getState().dismissedNotes).toEqual(['ACME'])
  })
})

describe('the Model toolbar on a stock', () => {
  const trades = (): TradesResponse['trades'] => (mockRequest('/trades') as TradesResponse).trades

  it('presses neither pill, shows the symbol, disables the setups, and a pill switches back', async () => {
    const user = userEvent.setup()
    onAcme()
    renderWithClient(<ModelTab trades={trades()} />)
    const group = screen.getByRole('group', { name: 'Chain underlying' })
    expect(within(group).getByRole('button', { name: 'SPX' })).toHaveAttribute('aria-pressed', 'false')
    expect(within(group).getByRole('button', { name: 'XSP' })).toHaveAttribute('aria-pressed', 'false')
    expect(box()).toHaveValue('ACME')
    for (const name of ['M200 CD', 'M200 CDS', 'STT']) {
      const button = screen.getByRole('button', { name })
      expect(button).toBeDisabled()
      expect(button).toHaveAttribute('title', 'This plan is defined for SPX')
    }
    await user.click(within(group).getByRole('button', { name: 'XSP' }))
    await waitFor(() => expect(useAppStore.getState().group).toBe('SPX'))
    await waitFor(() => expect(useAppStore.getState().model.underlying).toBe('XSP'))
  })
})

describe('price steps and decimals', () => {
  it('follow the size of the price', () => {
    expect(priceSteps(7750)).toEqual({ range: 25, spot: 5, whatIf: 1 })
    expect(priceSteps(187.5)).toEqual({ range: 1, spot: 1, whatIf: 0.5 })
    expect(priceSteps(42)).toEqual({ range: 0.5, spot: 0.25, whatIf: 0.1 })
    expect([priceDp(7750), priceDp(187.5), priceDp(42)]).toEqual([0, 1, 2])
  })
})
