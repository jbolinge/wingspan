import { act, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it } from 'vitest'
import { mockSnapshot } from '../api/mock'
import { queryKeys } from '../api/queries'
import type { MarketSnapshot } from '../api/types'
import { formatAsOf } from '../lib/timeTravel'
import { useAppStore } from '../store/appStore'
import { renderWithClient, resetAppStore } from '../test/utils'
import { StatusBar } from './StatusBar'

beforeEach(() => resetAppStore())

describe('StatusBar', () => {
  it('names the provider actually in use and why the preferred one was skipped', async () => {
    renderWithClient(<StatusBar streamStatus="mock" />)
    expect(await screen.findByText('DELAYED · yfinance')).toBeInTheDocument()
    expect(screen.getByText(/Schwab: token file missing/)).toBeInTheDocument()
  })

  /**
   * The two ladders are independent — a live spot with statement marks for
   * the chain is the flagship offline case — so the tooltip must name each
   * capability's own source, not the pill's single worst-of-the-two.
   */
  it('names the spot and option sources independently in the tooltip', async () => {
    const user = userEvent.setup()
    const { client } = renderWithClient(<StatusBar streamStatus="mock" />)
    await screen.findByText('DELAYED · yfinance')

    const mixed: MarketSnapshot = {
      ...mockSnapshot(),
      spot_source: 'schwab',
      option_source: 'statement',
    }
    act(() => client.setQueryData(queryKeys.snapshot('SPX'), mixed))

    await user.hover(await screen.findByText(/^OFFLINE · statement marks/))
    const tip = await screen.findByRole('tooltip')
    expect(tip).toHaveTextContent('spot: Schwab · options: statement marks')
  })

  it('shows the SPX tape with its change', async () => {
    renderWithClient(<StatusBar streamStatus="mock" />)
    expect(await screen.findByText('SPX')).toBeInTheDocument()
    expect(await screen.findByText('7,750.00')).toBeInTheDocument()
    expect(screen.getByText(/-12\.50/)).toBeInTheDocument()
  })

  it('flags that responses are coming from the mock layer', async () => {
    renderWithClient(<StatusBar streamStatus="mock" />)
    expect(await screen.findByText(/^mock/)).toBeInTheDocument()
  })

  it('exposes the tape state as an accessible label', async () => {
    renderWithClient(<StatusBar streamStatus="open" />)
    expect(await screen.findByLabelText('live')).toBeInTheDocument()
  })

  it('toggles the theme through the store', async () => {
    const user = userEvent.setup()
    renderWithClient(<StatusBar streamStatus="mock" />)
    await user.click(await screen.findByLabelText('Switch to the light theme'))
    expect(useAppStore.getState().theme).toBe('light')
    await user.click(await screen.findByLabelText('Switch to the dark theme'))
    expect(useAppStore.getState().theme).toBe('dark')
  })

  it('re-reads the trade source on demand', async () => {
    const user = userEvent.setup()
    const { client } = renderWithClient(<StatusBar streamStatus="mock" />)
    await screen.findByText('DELAYED · yfinance')
    await user.click(screen.getByRole('button', { name: /reload/ }))
    await waitFor(() => expect(client.isFetching()).toBe(0))
    expect(screen.getByRole('button', { name: /reload/ })).toBeEnabled()
  })

  it('reads HISTORY with a fixed as-of and no ticking age while travelling', async () => {
    const { client } = renderWithClient(<StatusBar streamStatus="mock" />)
    await screen.findByText('DELAYED · yfinance')
    act(() => client.setQueryData(queryKeys.snapshot('SPX'), { ...mockSnapshot(), historical: true }))
    expect(await screen.findByText('HISTORY · yfinance')).toBeInTheDocument()
    expect(screen.queryByText(/DELAYED|STALE|OFFLINE/)).toBeNull()
    expect(screen.getByText(/as of/)).not.toHaveTextContent(/\(\d+s|ago|—\)/)
  })

  it('dates the snapshot tooltip while travelling: a clock time alone is ambiguous for a past day', async () => {
    const user = userEvent.setup()
    const { client } = renderWithClient(<StatusBar streamStatus="mock" />)
    await screen.findByText('DELAYED · yfinance')
    const past = { ...mockSnapshot(), historical: true, as_of: '2026-08-25T14:00:00Z' }
    act(() => client.setQueryData(queryKeys.snapshot('SPX'), past))
    await screen.findByText('HISTORY · yfinance')
    await user.hover(screen.getByText(/as of/))
    const tip = await screen.findByRole('tooltip')
    expect(tip).toHaveTextContent(`Historical snapshot as of ${formatAsOf(past.as_of)}`)
    expect(tip).toHaveTextContent(/2026/)
  })
})

describe('StatusBar with Theta Data', () => {
  it('names Theta Data on the live pill and in the tooltip', async () => {
    const user = userEvent.setup()
    const { client } = renderWithClient(<StatusBar streamStatus="mock" />)
    await screen.findByText('DELAYED · yfinance')
    const live: MarketSnapshot = {
      ...mockSnapshot(),
      spot_source: 'thetadata',
      option_source: 'thetadata',
      degraded: [],
    }
    act(() => client.setQueryData(queryKeys.snapshot('SPX'), live))
    await user.hover(await screen.findByText('LIVE · Theta Data'))
    expect(await screen.findByRole('tooltip')).toHaveTextContent('spot: Theta Data · options: Theta Data')
  })

  it('reads HISTORY · Theta Data while time travelling', async () => {
    const { client } = renderWithClient(<StatusBar streamStatus="mock" />)
    await screen.findByText('DELAYED · yfinance')
    const past: MarketSnapshot = {
      ...mockSnapshot(),
      spot_source: 'thetadata',
      option_source: 'thetadata',
      degraded: [],
      historical: true,
    }
    act(() => client.setQueryData(queryKeys.snapshot('SPX'), past))
    expect(await screen.findByText('HISTORY · Theta Data')).toBeInTheDocument()
  })
})
