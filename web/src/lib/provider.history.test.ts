import { describe, expect, it } from 'vitest'
import { mockSnapshot } from '../api/mock'
import { providerPill } from './provider'

describe('providerPill while travelling', () => {
  const old = new Date('2030-01-01T00:00:00Z')
  it('reads HISTORY with the info tone whatever the age', () => {
    const snapshot = { ...mockSnapshot(), historical: true, spot_source: 'fixture' as const, option_source: 'fixture' as const }
    const pill = providerPill(snapshot, old)
    expect(pill.state).toBe('HISTORY')
    expect(pill.label).toBe('HISTORY · fixture')
    expect(pill.tone).toBe('info')
  })
  it('never says STALE or OFFLINE for an old cache or statement source', () => {
    for (const source of ['cache', 'statement'] as const) {
      const pill = providerPill({ ...mockSnapshot(), option_source: source }, old, true)
      expect(pill.label).toBe(`HISTORY · ${source === 'cache' ? 'cache' : 'statement marks'}`)
    }
  })
  it('is unchanged while live', () => {
    expect(providerPill(mockSnapshot()).state).toBe('DELAYED')
  })
})
