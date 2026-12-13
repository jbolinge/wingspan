import { describe, expect, it } from 'vitest'
import {
  compareMonth,
  dayDisabledReason,
  formatAppTime,
  formatAsOf,
  formatNewYork,
  monthGrid,
  newYorkTimeOf,
  sessionSlots,
  shiftMonth,
  yearMonthOf,
} from './timeTravel'

const CHICAGO = 'America/Chicago'

describe('formatting', () => {
  it('writes the app time on the given zone with its abbreviation', () => {
    expect(formatAppTime('2026-08-31T16:00:00Z', CHICAGO)).toBe('Mon Aug 31, 2026 · 11:00 AM CDT')
    expect(formatNewYork('2026-08-31T16:00:00Z')).toBe('Mon Aug 31, 2026 · 12:00 PM EDT')
    expect(formatAsOf('2026-08-31T16:00:00Z', CHICAGO)).toBe('Aug 31, 2026 11:00 AM CDT')
  })

  it('survives the DST change without offset arithmetic', () => {
    // 2026-11-01 is the fall-back Sunday; Monday is EST.
    expect(formatNewYork('2026-11-02T14:30:00Z')).toContain('9:30 AM EST')
    expect(formatNewYork('2026-10-30T13:30:00Z')).toContain('9:30 AM EDT')
    expect(newYorkTimeOf('2026-11-02T14:30:00Z')).toBe('09:30')
    expect(newYorkTimeOf('2026-10-30T13:30:00Z')).toBe('09:30')
  })

  it('is a dash for garbage', () => {
    expect(formatAppTime('nope', CHICAGO)).toBe('—')
  })
})

describe('month grid', () => {
  it('starts on Sunday and pads with nulls', () => {
    // 2026-08-01 is a Saturday.
    const weeks = monthGrid({ year: 2026, month: 8 })
    expect(weeks[0]).toEqual([null, null, null, null, null, null, '2026-08-01'])
    expect(weeks[1]?.[0]).toBe('2026-08-02')
    expect(weeks.every((w) => w.length === 7)).toBe(true)
    const days = weeks.flat().filter((d) => d !== null)
    expect(days).toHaveLength(31)
    expect(days.at(-1)).toBe('2026-08-31')
  })

  it('shifts months across a year boundary', () => {
    expect(shiftMonth({ year: 2026, month: 1 }, -1)).toEqual({ year: 2025, month: 12 })
    expect(shiftMonth({ year: 2026, month: 12 }, 1)).toEqual({ year: 2027, month: 1 })
    expect(compareMonth(yearMonthOf('2026-08-31'), { year: 2026, month: 9 })).toBeLessThan(0)
  })
})

describe('dayDisabledReason', () => {
  const present = '2026-08-31'
  it('allows an ordinary past trading day', () => {
    expect(dayDisabledReason('2026-08-25', present, '2025-08-30')).toBeNull()
    expect(dayDisabledReason('2026-08-31', present, null)).toBeNull()
  })
  it('refuses weekends, holidays, the future and before earliest', () => {
    expect(dayDisabledReason('2026-08-29', present, null)).toMatch(/closed/)
    expect(dayDisabledReason('2026-09-07', '2026-09-30', null)).toMatch(/closed/) // Labor Day
    expect(dayDisabledReason('2026-09-01', present, null)).toMatch(/future/)
    expect(dayDisabledReason('2025-08-28', present, '2025-08-30')).toMatch(/first available/)
  })
})

describe('sessionSlots', () => {
  it('lists every 15 minutes, open and close included', () => {
    const slots = sessionSlots(
      { open: '2026-08-31T13:30:00Z', close: '2026-08-31T20:00:00Z' },
      CHICAGO,
    )
    expect(slots).toHaveLength(27)
    expect(slots[0]).toMatchObject({ value: '09:30', label: '8:30 AM CDT' })
    expect(slots.at(-1)).toMatchObject({ value: '16:00', label: '3:00 PM CDT' })
  })
  it('ends at 13:00 on an early close', () => {
    // 2026-11-27, the day after Thanksgiving, EST.
    const slots = sessionSlots({ open: '2026-11-27T14:30:00Z', close: '2026-11-27T18:00:00Z' })
    expect(slots).toHaveLength(15)
    expect(slots.at(-1)?.value).toBe('13:00')
  })
  it('is empty without a session', () => {
    expect(sessionSlots(null)).toEqual([])
  })
})
