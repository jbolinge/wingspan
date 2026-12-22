import { render, screen, waitFor, within } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { getMockGreeksMode, mockRequest, setMockGreeksMode } from '../api/mock'
import { queryKeys } from '../api/queries'
import type { OptionContract, Trade, TradesResponse } from '../api/types'
import { useAppStore, type ModelLeg } from '../store/appStore'
import { renderWithClient, resetAppStore } from '../test/utils'
import { ModelTicket } from './model/ModelTicket'
import { PortfolioCards } from './PortfolioCards'
import { PositionsTable } from './PositionsTable'

beforeEach(() => {
  resetAppStore()
  vi.useFakeTimers({ toFake: ['Date'] })
  vi.setSystemTime(new Date('2026-08-31T16:00:00Z'))
})
afterEach(() => {
  vi.useRealTimers()
  setMockGreeksMode('computed')
})

const trades = () => mockRequest('/trades') as TradesResponse

describe('greeks-source indicator: PortfolioCards', () => {
  it('renders nothing in the demo (everything computed)', async () => {
    const response = trades()
    const { client } = renderWithClient(
      <PortfolioCards trades={response.trades} portfolioAll={response.portfolio_all} selected={[]} />,
    )
    await screen.findByText('All open trades')
    // The chip's other input is the snapshot's greeks_mode: assert only once
    // it has arrived, so an absent chip is the answer, not a race.
    await waitFor(() => expect(client.getQueryData(queryKeys.snapshot('SPX'))).toBeDefined())
    expect(screen.queryByTestId('greeks-source')).not.toBeInTheDocument()
  })

  it('shows the chip once the wire says delta/theta/vega are Theta Data', async () => {
    setMockGreeksMode('thetadata')
    const response = trades()
    renderWithClient(
      <PortfolioCards trades={response.trades} portfolioAll={response.portfolio_all} selected={[]} />,
    )
    const chip = await screen.findByTestId('greeks-source')
    expect(chip).toHaveTextContent('Greeks: Theta Data (gamma computed)')
  })

  it('says computed when the setting is on but the wire says nothing came from Theta Data', async () => {
    setMockGreeksMode('thetadata')
    const response = trades()
    const stats = {
      ...response.portfolio_all,
      greeks_source: { delta: 'computed', gamma: 'computed', theta: 'computed', vega: 'computed' },
    }
    renderWithClient(<PortfolioCards trades={response.trades} portfolioAll={stats} selected={[]} />)
    await waitFor(() =>
      expect(screen.getByTestId('greeks-source')).toHaveTextContent('Greeks: computed'),
    )
  })
})

describe('greeks-source indicator: PositionsTable headers', () => {
  const render_ = (rows: Trade[], greeksSource?: TradesResponse['portfolio_all']['greeks_source']) =>
    render(<PositionsTable trades={rows} weightedVegaReference="30d" greeksSource={greeksSource} />)

  it('adds the origin to the Δ Θ V tips but not to Γ when gamma is computed', () => {
    render_(trades().trades, {
      delta: 'thetadata',
      gamma: 'computed',
      theta: 'thetadata',
      vega: 'thetadata',
    })
    const tipOf = (label: string) => {
      const header = screen.getByTitle(`Sort by ${label}`).closest('th') as HTMLElement
      return within(header).getByText('ⓘ').closest('[title]')?.getAttribute('title') ?? ''
    }
    expect(tipOf('Δ')).toMatch(/Source: Theta Data\./)
    expect(tipOf('Θ')).toMatch(/Source: Theta Data\./)
    expect(tipOf('V')).toMatch(/Source: Theta Data\./)
    expect(tipOf('W.V')).toMatch(/Source: Theta Data\./)
    expect(tipOf('Γ')).not.toMatch(/Source:/)
  })

  it('is unchanged when everything is computed', () => {
    render_(trades().trades, undefined)
    const header = screen.getByTitle('Sort by Δ').closest('th') as HTMLElement
    expect(header.innerHTML).not.toMatch(/Source:/)
  })
})

describe('greeks-source indicator: ModelTicket', () => {
  const contract: OptionContract = {
    underlying: 'SPX',
    root: 'SPX',
    expiry: '2026-10-16',
    settlement: 'am',
    strike: 7500,
    right: 'put',
    multiplier: 100,
    osi: 'SPX   261016P07500000',
    tos_code: 'SPX261016P7500',
  }
  const legs: ModelLeg[] = [{ contract, qty: -1 }]

  it('shows no chip in the demo', async () => {
    const { client } = renderWithClient(<ModelTicket legs={legs} marks={new Map()} include selectedIds={[]} />)
    const table = await screen.findByRole('table', { name: 'Greeks' })
    // Wait for the numbers themselves ('…' is a line still loading) and the
    // snapshot's greeks_mode: the chip can only appear after both.
    await waitFor(() => {
      expect(within(table).queryAllByText('…')).toHaveLength(0)
      expect(client.getQueryData(queryKeys.snapshot('SPX'))).toBeDefined()
    })
    // Every line answered (a refused one would show '—' and no greeks_source).
    expect(within(table).queryAllByText('—')).toHaveLength(0)
    expect(screen.queryByTestId('greeks-source')).not.toBeInTheDocument()
  })

  it('shows one chip above the greeks table when the wire marks Theta Data greeks', async () => {
    setMockGreeksMode('thetadata')
    expect(getMockGreeksMode()).toBe('thetadata')
    useAppStore.setState({ model: { ...useAppStore.getState().model } })
    renderWithClient(<ModelTicket legs={legs} marks={new Map()} include selectedIds={[]} />)
    const chip = await screen.findByTestId('greeks-source')
    expect(chip).toHaveTextContent('Greeks: Theta Data (gamma computed)')
    expect(screen.getAllByTestId('greeks-source')).toHaveLength(1)
  })
})
