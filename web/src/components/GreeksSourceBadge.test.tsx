import { render, screen } from '@testing-library/react'
import { describe, expect, it } from 'vitest'
import type { GreeksSource } from '../api/types'
import { ALL_COMPUTED } from '../lib/greeksSource'
import { GreeksSourceBadge } from './GreeksSourceBadge'

const STANDARD: GreeksSource = { delta: 'thetadata', gamma: 'computed', theta: 'thetadata', vega: 'thetadata' }

describe('GreeksSourceBadge', () => {
  it('renders nothing when everything is computed', () => {
    const { container } = render(<GreeksSourceBadge source={ALL_COMPUTED} mode="computed" />)
    expect(container).toBeEmptyDOMElement()
    const absent = render(<GreeksSourceBadge />)
    expect(absent.container).toBeEmptyDOMElement()
  })

  it('names Theta Data and says gamma is computed, with an accessible name and a tooltip', () => {
    render(<GreeksSourceBadge source={STANDARD} mode="thetadata" />)
    const chip = screen.getByTestId('greeks-source')
    expect(chip).toHaveTextContent('Greeks: Theta Data (gamma computed)')
    expect(chip).toHaveAccessibleName(/Greeks: Theta Data \(gamma computed\)\. Δ Theta Data · Γ computed by Wingspan/)
    expect(chip.parentElement).toHaveAttribute('title', expect.stringContaining('Γ computed by Wingspan'))
  })

  it('says computed when the setting is on but nothing came from Theta Data', () => {
    render(<GreeksSourceBadge source={ALL_COMPUTED} mode="thetadata" />)
    expect(screen.getByTestId('greeks-source')).toHaveTextContent('Greeks: computed')
  })
})
