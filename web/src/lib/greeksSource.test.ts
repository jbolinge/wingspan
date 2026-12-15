import { describe, expect, it } from 'vitest'
import type { GreeksSource } from '../api/types'
import {
  ALL_COMPUTED,
  describeGreeksSource,
  greekOriginTitle,
  hasProviderGreeks,
  mergeGreeksSources,
} from './greeksSource'

const STANDARD: GreeksSource = { delta: 'thetadata', gamma: 'computed', theta: 'thetadata', vega: 'thetadata' }
const PRO: GreeksSource = { delta: 'thetadata', gamma: 'thetadata', theta: 'thetadata', vega: 'thetadata' }

describe('describeGreeksSource', () => {
  it('says nothing when everything is computed and the setting is off', () => {
    expect(describeGreeksSource(ALL_COMPUTED, 'computed')).toBeNull()
    expect(describeGreeksSource(ALL_COMPUTED, undefined)).toBeNull()
    expect(describeGreeksSource(undefined, undefined)).toBeNull()
    expect(describeGreeksSource(null, 'computed')).toBeNull()
  })

  it('says every greek is computed when Theta Data was asked for but gave none', () => {
    for (const source of [ALL_COMPUTED, undefined, null]) {
      const note = describeGreeksSource(source, 'thetadata')
      expect(note?.label).toBe('Greeks: computed')
      expect(note?.tone).toBe('muted')
      expect(note?.title).toMatch(/none of these came from Theta Data/)
    }
  })

  it('names gamma as computed on an Options Standard book', () => {
    const note = describeGreeksSource(STANDARD, 'thetadata')
    expect(note?.label).toBe('Greeks: Theta Data (gamma computed)')
    expect(note?.tone).toBe('info')
    expect(note?.title).toContain('Δ Theta Data')
    expect(note?.title).toContain('Γ computed by Wingspan')
    expect(note?.title).toContain('Θ Theta Data')
    expect(note?.title).toContain('V Theta Data')
    expect(note?.title).toMatch(/risk graph, T\+n lines and what-ifs are always computed by Wingspan\.$/)
  })

  it('names a Pro book plainly', () => {
    expect(describeGreeksSource(PRO, 'thetadata')?.label).toBe('Greeks: Theta Data')
  })

  it('is driven by the wire field, not the setting', () => {
    expect(describeGreeksSource(STANDARD, 'computed')?.label).toBe('Greeks: Theta Data (gamma computed)')
    expect(describeGreeksSource(STANDARD, undefined)?.tone).toBe('info')
  })

  it('calls mixed totals partly Theta Data and says so per greek', () => {
    const mixed: GreeksSource = { delta: 'mixed', gamma: 'computed', theta: 'mixed', vega: 'mixed' }
    const note = describeGreeksSource(mixed, 'thetadata')
    expect(note?.label).toBe('Greeks: partly Theta Data')
    expect(note?.title).toContain('Δ some legs Theta Data')
  })

  it('treats an unknown origin as partly Theta Data rather than hiding it', () => {
    const odd: GreeksSource = { ...ALL_COMPUTED, delta: 'somebody-else' }
    expect(describeGreeksSource(odd, 'computed')?.label).toBe('Greeks: partly Theta Data')
  })
})

describe('helpers', () => {
  it('hasProviderGreeks', () => {
    expect(hasProviderGreeks(undefined)).toBe(false)
    expect(hasProviderGreeks(ALL_COMPUTED)).toBe(false)
    expect(hasProviderGreeks(STANDARD)).toBe(true)
  })

  it('greekOriginTitle is silent for computed greeks', () => {
    expect(greekOriginTitle(STANDARD, 'delta')).toBe('Theta Data')
    expect(greekOriginTitle(STANDARD, 'gamma')).toBeUndefined()
    expect(greekOriginTitle(undefined, 'delta')).toBeUndefined()
  })

  it('mergeGreeksSources marks a disagreement mixed', () => {
    expect(mergeGreeksSources([])).toEqual(ALL_COMPUTED)
    expect(mergeGreeksSources([STANDARD, STANDARD])).toEqual(STANDARD)
    expect(mergeGreeksSources([STANDARD, ALL_COMPUTED, undefined])).toEqual({
      delta: 'mixed',
      gamma: 'computed',
      theta: 'mixed',
      vega: 'mixed',
    })
  })
})
